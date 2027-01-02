//! 订阅活动里的落选原因比契约详细（官方 60cc752f5）：写明规则组名称、逐档结论与洗版没升级的原因。
//! 与 Python 契约比对前换回原来统一的那一句。

use mp_core::pyjson::dumps_default;
use serde_json::{Map, Value, json};

const PYTHON: &str = "不符合优先级过滤规则";

/// 把表快照里订阅活动的落选原因换回契约的写法。
pub fn as_python(tables: &Value) -> Value {
    match tables {
        Value::String(text) if text.starts_with('{') => match serde_json::from_str(text) {
            Ok(Value::Object(fields)) => {
                let before = Value::Object(fields);
                let after = restore(&before);
                if before == after {
                    tables.clone()
                } else {
                    json!(dumps_default(&after))
                }
            }
            _ => tables.clone(),
        },
        Value::Array(items) => items.iter().map(as_python).collect(),
        Value::Object(fields) => fields
            .iter()
            .map(|(name, value)| (name.clone(), as_python(value)))
            .collect::<Map<_, _>>()
            .into(),
        other => other.clone(),
    }
}

fn restore(value: &Value) -> Value {
    match value {
        Value::String(text) => json!(reason(text)),
        Value::Array(items) => items.iter().map(restore).collect(),
        Value::Object(fields) => {
            let mut out = Map::new();
            for (name, value) in fields {
                let value = match (name.as_str(), value) {
                    ("priority_levels", _) => continue,
                    ("rejection_reasons", Value::Object(counts)) => merged(counts),
                    _ => restore(value),
                };
                out.insert(name.clone(), value);
            }
            out.into()
        }
        other => other.clone(),
    }
}

fn reason(text: &str) -> String {
    let mut text = text
        .replace("优先级未达到当前模式的升级条件", PYTHON)
        .replace("优先级低于或等于已下载版本", PYTHON);
    while let Some((head, tail)) = text.split_once("未命中优先级规则组「") {
        let (_, tail) = tail.split_once('」').unwrap();
        text = format!("{head}{PYTHON}{tail}");
    }
    text
}

/// 换回同一句后把次数合并，仍按次数从多到少、同次数按文字排列。
fn merged(counts: &Map<String, Value>) -> Value {
    let mut found: Vec<(String, i64)> = Vec::new();
    for (name, count) in counts {
        let (name, count) = (reason(name), count.as_i64().unwrap());
        match found.iter_mut().find(|(known, _)| *known == name) {
            Some(known) => known.1 += count,
            None => found.push((name, count)),
        }
    }
    found.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    found
        .into_iter()
        .map(|(name, count)| (name, json!(count)))
        .collect::<Map<_, _>>()
        .into()
}
