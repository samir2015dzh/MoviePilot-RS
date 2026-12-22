//! `contracts/rss/feed.json`：订阅报文的两种解析与订阅文档判断逐条对拍。

use jiff::tz::TimeZone;
use mp_rss::feed::{RssItem, is_rss_document, parse_fast, parse_lenient};
use serde_json::{Value, json};

fn render(items: Option<Vec<RssItem>>) -> Value {
    items.map_or(Value::Null, |items| {
        items
            .into_iter()
            .map(|item| {
                let mut value = json!({
                    "title": item.title, "enclosure": item.enclosure, "size": item.size,
                    "description": item.description, "link": item.link, "pubdate": item.pubdate,
                });
                if let Some(nickname) = item.nickname {
                    value["nickname"] = nickname.into();
                }
                value
            })
            .collect()
    })
}

/// 大小统一按浮点数比较。
fn expected(value: &Value) -> Value {
    let mut value = value.clone();
    for item in value.as_array_mut().into_iter().flatten() {
        item["size"] = item["size"].as_f64().into();
    }
    value
}

#[test]
fn matches_python_contract() {
    let path = std::env::var("RSS_FEED_CONTRACT").unwrap_or_else(|_| {
        concat!(env!("CARGO_MANIFEST_DIR"), "/../../contracts/rss/feed.json").to_owned()
    });
    let contract: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let tz = TimeZone::get(contract["timezone"].as_str().unwrap()).unwrap();
    let mut wrong = Vec::new();
    for case in contract["cases"].as_array().unwrap() {
        let xml = case["xml"].as_str().unwrap();
        let fast = render(parse_fast(xml, 1001, &tz).ok());
        let lenient = render(parse_lenient(xml, &tz));
        for (name, got) in [("fast", fast), ("lenient", lenient)] {
            if case.get(name).is_some_and(|want| got != expected(want)) {
                wrong.push(format!(
                    "{name} {xml:?}\n  期望 {}\n  实际 {got}",
                    case[name]
                ));
            }
        }
        if case["document"] != is_rss_document(xml) {
            wrong.push(format!("document {xml:?} 期望 {}", case["document"]));
        }
    }
    let count = |name: &str| wrong.iter().filter(|w| w.starts_with(name)).count();
    let counts = [count("fast"), count("lenient"), count("document")];
    wrong.sort_by_key(String::len);
    wrong.truncate(25);
    assert!(wrong.is_empty(), "{counts:?}\n{}", wrong.join("\n"));
}
