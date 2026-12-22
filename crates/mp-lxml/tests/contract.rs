//! 回放 `contracts/lxml/*.json`：树形与 `XPath` 结果逐条和真实 lxml 比对。
//!
//! 环境变量 `MP_LXML_CONTRACT` 可指向仓库外的大规模样本（见 `scripts/export_lxml_contract.py`）。

use std::path::PathBuf;

use mp_lxml::{Document, Node, Value as XValue};
use serde_json::{Value, json};

fn load(name: &str) -> Vec<Value> {
    let dir = std::env::var_os("MP_LXML_CONTRACT").map_or_else(
        || PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../contracts/lxml"),
        PathBuf::from,
    );
    let text = std::fs::read_to_string(dir.join(format!("{name}.json"))).expect("契约存在");
    let data: Value = serde_json::from_str(&text).expect("契约是合法 JSON");
    data["cases"].as_array().expect("cases 是数组").clone()
}

fn dump(document: &Document) -> Value {
    let mut out = Vec::new();
    for node in document.root().select("//node()").expect("表达式合法") {
        let depth = node
            .xpath("count(ancestor::*)")
            .expect("表达式合法")
            .number();
        #[allow(clippy::cast_possible_truncation)] // 深度不超过 256
        let depth = depth as i64;
        out.push(if node.is_element() {
            let mut attrs = serde_json::Map::new();
            for attr in node.select("@*").expect("表达式合法") {
                let name = attr.xpath("name(.)").expect("表达式合法").string();
                attrs.insert(name, Value::String(attr.string()));
            }
            json!([depth, node.name(), attrs])
        } else if node.xpath("self::comment()").expect("表达式合法").boolean() {
            json!([depth, null, node.string()])
        } else {
            json!([depth, node.string()])
        });
    }
    Value::Array(out)
}

fn number(value: f64) -> Value {
    if value.is_nan() {
        json!("nan")
    } else if value.is_infinite() {
        json!(if value > 0.0 { "inf" } else { "-inf" })
    } else {
        json!(value)
    }
}

fn evaluate(root: Node<'_>, expression: &str) -> Value {
    match root.xpath(expression) {
        Err(_) => json!({"error": true}),
        Ok(XValue::Boolean(value)) => json!({"boolean": value}),
        Ok(XValue::Number(value)) => json!({"number": number(value)}),
        Ok(XValue::Text(value)) => json!({"string": value}),
        Ok(XValue::Nodes(nodes)) => {
            let nodes: Vec<Value> = nodes
                .into_iter()
                .map(|node| {
                    let kind = if node.is_element() {
                        node.name().to_owned()
                    } else if node.xpath("self::comment()").expect("表达式合法").boolean() {
                        "comment".to_owned()
                    } else {
                        match node.xpath("name(.)").expect("表达式合法").string() {
                            name if name.is_empty() => name,
                            name => format!("@{name}"),
                        }
                    };
                    json!([kind, node.string()])
                })
                .collect();
            json!({"nodes": nodes})
        }
    }
}

#[test]
fn html_trees_match_lxml() {
    let mut failures = Vec::new();
    for case in load("html") {
        let html = case["html"].as_str().expect("html 是文本");
        let actual = Document::html(html).as_ref().map_or(Value::Null, dump);
        if actual != case["tree"] {
            failures.push(format!(
                "{html:?}\n  期望 {}\n  实际 {actual}",
                case["tree"]
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "{} 条不一致：\n{}",
        failures.len(),
        failures[..failures.len().min(8)].join("\n")
    );
}

#[test]
fn xpath_results_match_lxml() {
    let mut failures = Vec::new();
    for case in load("xpath") {
        let document =
            Document::html(case["html"].as_str().expect("html 是文本")).expect("有根元素");
        for (expression, expected) in case["results"].as_object().expect("results 是对象") {
            let actual = evaluate(document.root(), expression);
            if actual != *expected {
                failures.push(format!("{expression}\n  期望 {expected}\n  实际 {actual}"));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} 条不一致：\n{}",
        failures.len(),
        failures[..failures.len().min(12)].join("\n")
    );
}
