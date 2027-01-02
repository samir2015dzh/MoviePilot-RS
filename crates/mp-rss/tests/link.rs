//! `contracts/rss/link.json`：各站 RSS 配方、过期提示、链接规范与续期合并逐条对拍。

use mp_rss::link::{is_expired, normalize_link, recipe, renew_link};
use serde_json::{Value, json};

/// 官方 940c3e995（2026-12-27）换了几站的配方，契约仍是换之前导出的。
fn follow_upstream(case: &mut Value) {
    let host = case["url"].as_str().unwrap().to_lowercase();
    let result = &mut case["result"];
    if result["xpath"]
        .as_str()
        .is_some_and(|xpath| xpath.ends_with("/td/a[2]/@href"))
    {
        result["xpath"] = json!("//a[contains(@href, 'torrentrss.php')]/@href");
    } else if host.contains("//pttime.org") {
        result["xpath"] = json!(
            "//span[contains(@class, 'ccopy') and contains(@data-v, 'torrentrss.php') \
             and contains(@data-v, 'linktype=dl')]/@data-v"
        );
    } else if host.contains("//ourbits.club") {
        result["render"] = json!(true);
    } else if host.contains("//monikadesign.uk") {
        result["get"] = json!(true);
        result["xpath"] = json!(
            "(//a[contains(@href, '/rss/') and contains(normalize-space(.), 'RSS All Torrents') \
             and not(contains(normalize-space(.), 'Exclude'))])[1]/@href"
        );
    } else if host.contains("//audiences.me") {
        result["xpath"] =
            json!("//button[@data-rss-key='latest' and @data-rss-dl='1']/@data-rss-copy-text");
    }
}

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
    for mut case in cases("recipes") {
        follow_upstream(&mut case);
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
