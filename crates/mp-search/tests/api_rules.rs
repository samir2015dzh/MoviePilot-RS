//! `contracts/search_api/rules.json`：上次搜索参数的归一与手动分页的来源标识。

use mp_meta::MediaType;
use mp_search::manual::{decode_source, encode_source};
use mp_search::state::{SearchParams, normalize_params};
use serde_json::{Value, json};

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
fn normalized_params() {
    for case in contract("params") {
        let got = normalize_params(&case["params"]).map(Value::Object);
        assert_eq!(json!(got), case["normalized"], "{}", case["params"]);
    }
}

#[test]
fn built_params() {
    for case in contract("builds") {
        let query = &case["query"];
        let text = |name: &str| query[name].as_str().map(str::to_owned);
        // Python 省略 `area` 时取默认值 `title`，显式 `None` 才是空。
        let area = if query.get("area").is_some() {
            text("area")
        } else {
            Some("title".to_owned())
        };
        let params = SearchParams {
            keyword: text("keyword"),
            identity: text("media_source").zip(text("media_id")),
            mtype: query["mtype"].as_str().and_then(MediaType::from_zh),
            area,
            season: query["season"].as_i64(),
            sites: query["sites"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|site| site.as_i64().unwrap())
                .collect(),
        };
        assert_eq!(
            json!(params.build().map(Value::Object)),
            case["params"],
            "{query}"
        );
    }
}

#[test]
fn source_tokens() {
    for case in contract("encoded") {
        let part = |at: usize| case["parts"][at].as_str().unwrap();
        assert_eq!(
            encode_source(part(0), part(1), part(2)),
            case["source"].as_str().unwrap()
        );
    }
    for case in contract("sources") {
        let source = case["source"].as_str().unwrap();
        let want = &case["decoded"];
        match decode_source(source) {
            Some((site, keyword, id)) => assert_eq!(&json!([site, keyword, id]), want, "{source}"),
            None => assert!(want["error"].is_string(), "{source} 应解出 {want}"),
        }
    }
}
