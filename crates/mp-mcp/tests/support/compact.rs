//! 与导出脚本相同的结果压缩与比较，`mp-api` 的接口对拍也用它。

use mp_auth::mcpkey::secret_digest as sha256;
use mp_mcp::py;
use serde_json::{Map, Value, json};

/// 与导出脚本的 `compact` 相同：输入合同与长文本只留摘要。
pub fn compact(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = Map::new();
            for (name, item) in map {
                let schema = matches!(name.as_str(), "inputSchema" | "input_schema");
                let item = if schema && item.is_object() {
                    json!({
                        "sha256": sha256(&py::dumps(&item)),
                        "operations": item["properties"]["operation_id"]["enum"],
                    })
                } else {
                    compact(item)
                };
                out.insert(name, item);
            }
            Value::Object(out)
        }
        Value::Array(items) => items.into_iter().map(compact).collect(),
        Value::String(text) if text.chars().count() > 20000 => {
            json!({"sha256": sha256(&text), "chars": text.chars().count()})
        }
        other => other,
    }
}

/// 比较内容与键顺序。
pub fn same(actual: &Value, expected: &Value) -> bool {
    py::dumps(actual) == py::dumps(expected)
}
