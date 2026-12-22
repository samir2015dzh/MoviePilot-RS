//! 业务网关的输入合同：按级别与权限裁剪完整的 JSON Schema（Python `impl/api.py` 的 `_tier_mcp_input_schema` 与
//! `projection.py` 的 `filter_api_schema_for_user`）。

use std::collections::HashSet;
use std::sync::LazyLock;

use serde_json::{Map, Value};

use crate::catalog::{self, Tier};
use crate::confirm;

/// 完整合同，已除去不开放的操作和只被它们引用的类型定义。
static API_SCHEMA: LazyLock<Map<String, Value>> = LazyLock::new(|| {
    let mut document: Value =
        serde_json::from_str(include_str!("../../../contracts/mcp/api_schema.json"))
            .expect("输入合同是导出脚本生成的合法 JSON");
    let Value::Object(mut schema) = document["schema"].take() else {
        unreachable!("输入合同是一个对象")
    };
    if let Some(Value::Array(branches)) = schema.get_mut("oneOf") {
        branches.retain(|branch| branch_id(branch).is_some_and(catalog::is_available));
    }
    let mut used = HashSet::new();
    let mut pending = Vec::new();
    references(&schema["oneOf"], &mut pending);
    while let Some(name) = pending.pop() {
        if used.insert(name.clone()) {
            references(&schema["$defs"][&name], &mut pending);
        }
    }
    if let Some(Value::Object(definitions)) = schema.get_mut("$defs") {
        definitions.retain(|name, _| used.contains(name));
    }
    schema
});

fn references(node: &Value, found: &mut Vec<String>) {
    match node {
        Value::Array(items) => items.iter().for_each(|item| references(item, found)),
        Value::Object(map) => {
            for (key, value) in map {
                match value
                    .as_str()
                    .and_then(|text| text.strip_prefix("#/$defs/"))
                {
                    Some(name) if key == "$ref" => found.push(name.to_owned()),
                    _ => references(value, found),
                }
            }
        }
        _ => {}
    }
}

/// 全部开放操作的合同。
#[must_use]
pub fn full() -> &'static Map<String, Value> {
    &API_SCHEMA
}

/// 分支固定的操作标识。
fn branch_id(branch: &Value) -> Option<&str> {
    branch
        .get("properties")?
        .get("operation_id")?
        .get("const")?
        .as_str()
}

/// 一个操作的合同分支。
#[must_use]
pub fn branch(operation_id: &str) -> Option<&'static Value> {
    API_SCHEMA
        .get("oneOf")?
        .as_array()?
        .iter()
        .find(|branch| branch_id(branch) == Some(operation_id))
}

/// 共用的类型定义。
#[must_use]
pub fn definitions() -> &'static Value {
    static NONE: Value = Value::Null;
    API_SCHEMA.get("$defs").unwrap_or(&NONE)
}

/// 指定级别里 `allowed` 放行的操作组成的输入合同；一个也没有时为 `None`。
pub fn for_tier(tier: Tier, allowed: impl Fn(&str) -> bool) -> Option<Value> {
    let branches: Vec<&Value> = API_SCHEMA
        .get("oneOf")?
        .as_array()?
        .iter()
        .filter(|branch| {
            branch_id(branch).is_some_and(|id| {
                catalog::find(id).is_some_and(|operation| operation.tier == tier) && allowed(id)
            })
        })
        .collect();
    if branches.is_empty() {
        return None;
    }
    Some(build(&branches))
}

fn build(branches: &[&Value]) -> Value {
    let operations: Vec<Value> = branches
        .iter()
        .filter_map(|branch| branch_id(branch))
        .map(Value::from)
        .collect();
    let mut schema = Map::new();
    for (key, value) in full() {
        let value = match key.as_str() {
            "oneOf" => branches
                .iter()
                .map(|branch| {
                    let mut branch = (*branch).clone();
                    if let Some(Value::Object(properties)) = branch.get_mut("properties") {
                        properties.insert(confirm::TOKEN_FIELD.to_owned(), confirm::token_schema());
                    }
                    branch
                })
                .collect(),
            "properties" => {
                let mut properties = value.clone();
                properties["operation_id"]["enum"] = Value::Array(operations.clone());
                properties[confirm::TOKEN_FIELD] = confirm::token_schema();
                properties
            }
            _ => value.clone(),
        };
        schema.insert(key.clone(), value);
    }
    Value::Object(schema)
}
