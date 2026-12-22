//! `contracts/rss/link.json`：各站 RSS 配方、过期提示、链接规范与续期合并逐条对拍。

use mp_rss::link::{is_expired, normalize_link, recipe, renew_link};
use serde_json::{Value, json};

#[test]
fn matches_python_contract() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../contracts/rss/link.json");
    let contract: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let cases = |name: &str| contract[name].as_array().unwrap().clone();
    let mut wrong = Vec::new();
    let mut check = |case: &Value, got: Value| {
        if case["result"] != got {
            wrong.push(format!("{case}\n  实际 {got}"));
        }
    };
    for case in cases("recipes") {
        let got = recipe(case["url"].as_str().unwrap()).map_or(json!({"error": true}), |r| {
            json!({
                "url": r.url, "xpath": r.xpath, "params": r.params,
                "render": r.render, "get": r.get,
            })
        });
        check(&case, got);
    }
    for case in cases("expired") {
        check(
            &case,
            is_expired(case["text"].as_str().unwrap_or("")).into(),
        );
    }
    for case in cases("links") {
        let got = case["value"].as_str().and_then(|value| {
            normalize_link(
                value,
                case["base"].as_str().unwrap(),
                case["broad"].as_bool().unwrap(),
            )
        });
        check(&case, got.into());
    }
    for case in cases("renewals") {
        let got = renew_link(
            case["previous"].as_str(),
            case["generated"].as_str().unwrap(),
        );
        check(&case, got.into());
    }
    assert!(
        wrong.is_empty(),
        "{} 处：\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}
