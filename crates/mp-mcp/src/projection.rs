//! 工具输入合同的紧凑投影（Python `app/agent/tools/projection.py`）。
//!
//! 客户端用 `X-MCP-Schema-Mode: compact` 选择。超过 5000 字节的合同去掉组合关键字、类型定义与指向它们的引用，只留顶层
//! 对象合同，避免客户端自己压缩时把整份合同变成空对象。

use mp_core::pyjson::{DumpOptions, dumps};
use serde_json::{Map, Value, json};

const BUDGET: usize = 5000;
const REMOVED: [&str; 5] = ["oneOf", "anyOf", "allOf", "$defs", "definitions"];
const COMPOSITION: [&str; 3] = ["oneOf", "anyOf", "allOf"];
const REFERENCES: [&str; 2] = ["$ref", "$dynamicRef"];
const SCHEMA_MAPS: [&str; 4] = [
    "properties",
    "patternProperties",
    "dependentSchemas",
    "dependencies",
];
const SCHEMA_VALUES: [&str; 4] = [
    "items",
    "prefixItems",
    "additionalItems",
    "additionalProperties",
];
/// 引用已删除分支的说明，改写成不依赖分支的说法。
const REWRITES: [(&str, &str); 5] = [
    (
        "选择与 operation_id 匹配的 oneOf 分支，仅发送该分支声明的字段。集合分支还通过 x-moviepilot-collection 说明额外返回的集合元数据。",
        "选择 operation_id，仅发送该操作声明的字段；集合操作还通过 x-moviepilot-collection 说明额外返回的集合元数据。",
    ),
    (
        "白名单中的精确操作标识，用于选择对应 oneOf 分支。",
        "白名单中的精确操作标识。",
    ),
    (
        "仅替换选定操作固定路由占位符的资源身份；名称和类型必须匹配对应 oneOf 分支。",
        "仅替换选定操作固定路由占位符的资源标识；名称和类型以该操作的契约为准。",
    ),
    (
        "通过查询字符串发送的筛选和控制值；名称、类型、默认值和枚举必须匹配所选操作的 oneOf 分支。",
        "通过查询字符串发送的筛选和控制值；名称、类型、默认值和枚举以该操作的契约为准。",
    ),
    (
        "选定操作的请求值；必须匹配对应 oneOf 分支，标量与对象请求体不能互换。",
        "选定操作的请求值；标量与对象请求体不能互换。",
    ),
];

fn description(text: &str) -> Option<&str> {
    if let Some((_, rewritten)) = REWRITES.iter().find(|(original, _)| *original == text) {
        return Some(rewritten);
    }
    (!COMPOSITION.iter().any(|keyword| text.contains(keyword))).then_some(text)
}

/// 引用是否指向会被删除的位置。投影只删除名为关键字的模式节点，属性名恰好相同时不算。
fn dangling(pointer: &Value, removed: &[Vec<String>]) -> bool {
    let Some(pointer) = pointer.as_str().and_then(|text| text.strip_prefix("#/")) else {
        return false;
    };
    let parts: Vec<String> = percent_decode(pointer)
        .split('/')
        .map(|part| part.replace("~1", "/").replace("~0", "~"))
        .collect();
    removed.iter().any(|path| parts.starts_with(path))
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let hex = |offset: usize| {
            bytes
                .get(index + offset)
                .and_then(|byte| char::from(*byte).to_digit(16))
        };
        if bytes[index] == b'%'
            && let (Some(high), Some(low)) = (hex(1), hex(2))
            && let Ok(byte) = u8::try_from(high * 16 + low)
        {
            out.push(byte);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn removed_paths(node: &Value, path: &mut Vec<String>, found: &mut Vec<Vec<String>>) {
    walk(node, path, &mut |key, path| {
        if REMOVED.contains(&key) {
            let mut path = path.to_vec();
            path.push(key.to_owned());
            found.push(path);
        }
    });
}

/// 只遍历模式位置，对每个关键字调用 `visit`。
fn walk(node: &Value, path: &mut Vec<String>, visit: &mut impl FnMut(&str, &[String])) {
    match node {
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                path.push(index.to_string());
                walk(item, path, visit);
                path.pop();
            }
        }
        Value::Object(map) => {
            for (key, value) in map {
                visit(key, path);
                if REMOVED.contains(&key.as_str()) {
                    continue;
                }
                path.push(key.clone());
                match value {
                    Value::Object(children) if SCHEMA_MAPS.contains(&key.as_str()) => {
                        for (name, child) in children {
                            path.push(name.clone());
                            walk(child, path, visit);
                            path.pop();
                        }
                    }
                    _ if SCHEMA_VALUES.contains(&key.as_str()) => walk(value, path, visit),
                    _ => {}
                }
                path.pop();
            }
        }
        _ => {}
    }
}

fn node(value: &Value, removed: &[Vec<String>]) -> Value {
    match value {
        Value::Array(items) => items.iter().map(|item| node(item, removed)).collect(),
        Value::Object(map) => {
            let mut out = Map::new();
            for (key, value) in map {
                let name = key.as_str();
                if REMOVED.contains(&name)
                    || (REFERENCES.contains(&name) && dangling(value, removed))
                {
                    continue;
                }
                let projected = match value {
                    Value::String(text) if name == "description" => match description(text) {
                        Some(text) => text.into(),
                        None => continue,
                    },
                    Value::Object(children) if SCHEMA_MAPS.contains(&name) => children
                        .iter()
                        .map(|(name, child)| (name.clone(), node(child, removed)))
                        .collect::<Map<_, _>>()
                        .into(),
                    _ if SCHEMA_VALUES.contains(&name) => node(value, removed),
                    _ => value.clone(),
                };
                out.insert(key.clone(), projected);
            }
            Value::Object(out)
        }
        _ => value.clone(),
    }
}

/// 合同超过客户端的压缩阈值时返回紧凑投影，否则为 `None`（原样使用）。
#[must_use]
pub fn project(schema: &Value) -> Option<Value> {
    let options = DumpOptions::SORTED_COMPACT_UNICODE;
    if !schema.is_object() || dumps(schema, &options).len() <= BUDGET {
        return None;
    }
    let mut removed: Vec<Vec<String>> = REMOVED.iter().map(|key| vec![(*key).to_owned()]).collect();
    removed_paths(schema, &mut Vec::new(), &mut removed);
    let mut projected = node(schema, &removed);
    if projected.get("type").is_none() {
        projected["type"] = "object".into();
    }
    projected["x-moviepilot-schema-projection"] = json!({
        "mode": "compact",
        "reason": "client schema compaction replaces composition keywords with an empty schema",
        "full_schema_endpoint": "/api/v1/mcp/tools/{tool_name}/schema",
    });
    Some(projected)
}
