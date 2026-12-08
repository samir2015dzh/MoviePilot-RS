//! `/rule`：自定义过滤规则与规则组的读取（Python `app/api/endpoints/rule.py`、
//! `app/application/filtering.py`）。
//!
//! 规则串语法用与 Python `RuleParser` 相同的文法校验：原子为字母开头的字母数字串（或数字开头且
//! 含字母），运算符 `!`（非）、`&`（与）、`|`（或）与括号，层级用 `>` 分隔。语法错误时
//! `syntax_error` 的文案与 pyparsing 的英文提示不同（只给出层号与位置）。

use axum::extract::State;
use axum::http::Method;
use axum::response::Response;
use axum::routing::get;
use serde_json::{Map, Value, json};

use crate::AppState;
use crate::catalog;
use crate::query::Param;
use crate::registry::{Ctx, Guard, Route, route};
use crate::response::{self, ApiError};
use crate::routes::system::system_config;

/// 登记的路由。
pub fn routes() -> Vec<Route> {
    const CUSTOM: &[Param] = &[
        Param::str_list("rule_ids"),
        Param::bool("include_group_refs"),
    ];
    const GROUPS: &[Param] = &[Param::str_list("group_names"), Param::bool("include_usage")];
    vec![
        route(
            Method::GET,
            "/rule/custom",
            Guard::ActiveUser,
            CUSTOM,
            get(custom_rules),
        ),
        route(
            Method::GET,
            "/rule/groups",
            Guard::ActiveUser,
            GROUPS,
            get(rule_groups),
        ),
    ]
}

/// 全部字段都是 `Optional[str]` 的配置模型：按声明顺序输出，`exclude_none`，未知字段丢弃；
/// 字段不是字符串时为响应校验错误（500）。
fn str_model(value: &Value, fields: &[&str]) -> Result<Map<String, Value>, ApiError> {
    let Value::Object(object) = value else {
        return Err(ApiError::internal(&"过滤规则配置项不是对象"));
    };
    let mut out = Map::new();
    for field in fields {
        match object.get(*field) {
            None | Some(Value::Null) => {}
            Some(item @ Value::String(_)) => {
                out.insert((*field).to_owned(), item.clone());
            }
            Some(_) => {
                return Err(ApiError::internal(&format!(
                    "过滤规则字段 {field} 不是字符串"
                )));
            }
        }
    }
    Ok(out)
}

const CUSTOM_RULE_FIELDS: &[&str] = &[
    "id",
    "name",
    "include",
    "exclude",
    "size_range",
    "seeders",
    "publish_time",
];
const RULE_GROUP_FIELDS: &[&str] = &["name", "rule_string", "media_type", "category"];

async fn load_models(
    state: &AppState,
    key: &str,
    fields: &[&str],
) -> Result<Vec<Map<String, Value>>, ApiError> {
    let service = state.auth()?;
    let value = system_config(&service, key).await?;
    let Value::Array(items) = value else {
        return Ok(Vec::new());
    };
    items.iter().map(|item| str_model(item, fields)).collect()
}

/// Python `RULE_TOKEN_PATTERN`：`[A-Za-z][A-Za-z0-9]*|[0-9][A-Za-z0-9]+`，按出现顺序去重。
#[must_use]
pub fn extract_rule_tokens(rule_string: &str) -> Vec<String> {
    mp_filter::extract_rule_tokens(rule_string)
}

/// Python `parse_rule_string`：按 `>` 拆层并逐层校验语法（复用 [`mp_filter::parse_rule_string`]）。
pub fn parse_rule_string(rule_string: &str) -> Result<Value, String> {
    let parsed = mp_filter::parse_rule_string(rule_string)?;
    Ok(json!(parsed))
}

/// `GET /rule/custom`。
async fn custom_rules(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let mut rules = load_models(&state, "CustomFilterRules", CUSTOM_RULE_FIELDS).await?;
    if let Some(ids) = ctx.query.list("rule_ids").filter(|ids| !ids.is_empty()) {
        rules.retain(|rule| {
            rule.get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| ids.iter().any(|i| i == id))
        });
    }
    let include_refs = ctx.query.bool("include_group_refs").unwrap_or(true);
    let groups = if include_refs {
        load_models(&state, "UserFilterRuleGroups", RULE_GROUP_FIELDS).await?
    } else {
        Vec::new()
    };
    let rule_ids: Vec<String> = rules
        .iter()
        .filter_map(|rule| {
            rule.get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
        })
        .map(str::to_owned)
        .collect();
    let serialized: Vec<Value> = rules
        .into_iter()
        .filter(|rule| {
            rule.get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| !id.is_empty())
        })
        .map(|mut rule| {
            let id = rule
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let mut refs: Vec<String> = Vec::new();
            if include_refs && rule_ids.contains(&id) {
                for group in &groups {
                    let (Some(name), Some(rule_string)) = (
                        group
                            .get("name")
                            .and_then(Value::as_str)
                            .filter(|n| !n.is_empty()),
                        group
                            .get("rule_string")
                            .and_then(Value::as_str)
                            .filter(|r| !r.is_empty()),
                    ) else {
                        continue;
                    };
                    if extract_rule_tokens(rule_string).contains(&id) {
                        refs.push(name.to_owned());
                    }
                }
                refs.sort();
            }
            rule.insert("source".to_owned(), json!("custom"));
            rule.insert("referenced_by_rule_groups".to_owned(), json!(refs));
            Value::Object(rule)
        })
        .collect();
    Ok(response::ok(
        json!({ "count": serialized.len(), "rules": serialized }),
    ))
}

/// 规则组在全局配置与订阅上的引用（Python `collect_rule_group_usages`）。
async fn group_usages(
    state: &AppState,
    targets: &[String],
) -> Result<Map<String, Value>, ApiError> {
    let service = state.auth()?;
    let mut usage: Map<String, Value> = Map::new();
    for name in targets {
        usage.insert(name.clone(), catalog::default_rule_group_usage());
    }
    let wanted = |name: &str| targets.is_empty() || targets.iter().any(|t| t == name);
    for (key, flag) in [
        ("SearchFilterRuleGroups", "used_in_global_search"),
        ("SubscribeFilterRuleGroups", "used_in_global_subscribe"),
        ("BestVersionFilterRuleGroups", "used_in_global_best_version"),
    ] {
        let value = system_config(&service, key).await?;
        let mut names: Vec<String> = value
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .map(|item| match item {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        names.dedup();
        for name in names {
            if !wanted(&name) {
                continue;
            }
            let entry = usage
                .entry(name)
                .or_insert_with(catalog::default_rule_group_usage);
            entry[flag] = Value::Bool(true);
        }
    }
    for subscription in crate::store::subscription_groups(service.pool()).await? {
        let Value::Array(groups) = &subscription.filter_groups else {
            continue;
        };
        for group in groups {
            let name = match group {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            if !wanted(&name) {
                continue;
            }
            let entry = usage
                .entry(name)
                .or_insert_with(catalog::default_rule_group_usage);
            if let Some(list) = entry["subscribes"].as_array_mut() {
                list.push(json!({
                    "subscribe_id": subscription.id,
                    "name": subscription.name,
                    "season": subscription.season,
                    "type": subscription.kind,
                    "username": subscription.username,
                    "best_version": subscription.best_version,
                }));
            }
        }
    }
    Ok(usage)
}

/// `GET /rule/groups`。
async fn rule_groups(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let mut groups = load_models(&state, "UserFilterRuleGroups", RULE_GROUP_FIELDS).await?;
    if let Some(names) = ctx.query.list("group_names").filter(|n| !n.is_empty()) {
        groups.retain(|group| {
            group
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| names.iter().any(|n| n == name))
        });
    }
    let usage = if ctx.query.bool("include_usage").unwrap_or(true) {
        let targets: Vec<String> = groups
            .iter()
            .filter_map(|g| {
                g.get("name")
                    .and_then(Value::as_str)
                    .filter(|n| !n.is_empty())
            })
            .map(str::to_owned)
            .collect();
        group_usages(&state, &targets).await?
    } else {
        Map::new()
    };
    let serialized: Vec<Value> = groups
        .into_iter()
        .map(|mut group| {
            let rule_string = group
                .get("rule_string")
                .and_then(Value::as_str)
                .filter(|r| !r.is_empty())
                .map(str::to_owned);
            if let Some(rule_string) = rule_string {
                match parse_rule_string(&rule_string) {
                    Ok(parsed) => {
                        group.insert("levels".to_owned(), parsed["levels"].clone());
                        group.insert(
                            "referenced_rules".to_owned(),
                            parsed["referenced_rules"].clone(),
                        );
                        group.insert("syntax_valid".to_owned(), json!(true));
                    }
                    Err(error) => {
                        group.insert("syntax_valid".to_owned(), json!(false));
                        group.insert("syntax_error".to_owned(), json!(error));
                        group.insert(
                            "referenced_rules".to_owned(),
                            json!(extract_rule_tokens(&rule_string)),
                        );
                    }
                }
            } else {
                group.insert("syntax_valid".to_owned(), json!(false));
                group.insert("syntax_error".to_owned(), json!("rule_string 为空"));
                group.insert("referenced_rules".to_owned(), json!([]));
            }
            let name = group
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let group_usage = usage
                .get(name)
                .cloned()
                .unwrap_or_else(catalog::default_rule_group_usage);
            group.insert("usage".to_owned(), group_usage);
            Value::Object(group)
        })
        .collect();
    Ok(response::ok(json!({
        "count": serialized.len(),
        "rule_string_syntax": catalog::rule_string_syntax(),
        "rule_groups": serialized,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rule_strings() {
        let parsed = parse_rule_string(" CNSUB & 4K > !BLU | (HDR & 1080P) ").unwrap();
        assert_eq!(parsed["rule_string"], "CNSUB & 4K > !BLU | (HDR & 1080P)");
        assert_eq!(
            parsed["referenced_rules"],
            json!(["CNSUB", "4K", "BLU", "HDR", "1080P"])
        );
        assert!(parse_rule_string("A B").is_err());
        assert!(parse_rule_string("A > ").is_err());
        assert!(parse_rule_string("(A").is_err());
        assert!(parse_rule_string("1").is_err());
        assert_eq!(extract_rule_tokens("1 & 12 & A1"), ["12", "A1"]);
    }
}
