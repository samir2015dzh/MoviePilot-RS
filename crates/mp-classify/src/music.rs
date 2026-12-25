//! 官方版分类策略里的音乐部分（工单 #120）。
//!
//! Rust 版不处理音乐，结构校验也只接受电影和电视剧；官方版的默认策略却带着音乐分类与兜底。读取时用 [`without_music`]
//! 略去它们，否则整份策略都会被当成损坏；发布时用 [`restore_music`] 原样并回去，退回官方版后音乐分类还在。

use std::collections::BTreeSet;

use mp_meta::identity::MUSIC_TYPE as MUSIC;
use serde_json::{Map, Value};

const MUSIC_FIELD: &str = "music.";

fn is_music(value: &Value) -> bool {
    value.as_str() == Some(MUSIC)
}

fn music_categories(policy: &Map<String, Value>) -> BTreeSet<&str> {
    let categories = policy.get("categories").and_then(Value::as_array);
    categories
        .into_iter()
        .flatten()
        .filter(|category| is_music(&category["media_type"]))
        .filter_map(|category| category["id"].as_str())
        .collect()
}

/// 条件树是否用到音乐字段。
fn uses_music_field(condition: &Value) -> bool {
    match condition {
        Value::Object(node) => {
            let field = node.get("field").and_then(Value::as_str);
            field.is_some_and(|field| field.starts_with(MUSIC_FIELD))
                || ["all", "any", "not"]
                    .iter()
                    .filter_map(|key| node.get(*key))
                    .any(uses_music_field)
        }
        Value::Array(nodes) => nodes.iter().any(uses_music_field),
        _ => false,
    }
}

/// 只对音乐起作用的规则。
fn is_music_rule(rule: &Value, categories: &BTreeSet<&str>) -> bool {
    let types = rule["media_types"].as_array();
    types.is_some_and(|types| !types.is_empty() && types.iter().all(is_music))
        || rule["target"]["category_id"]
            .as_str()
            .is_some_and(|id| categories.contains(id))
        || uses_music_field(&rule["when"])
}

fn strip(policy: &mut Map<String, Value>) {
    let ids: BTreeSet<String> = music_categories(policy)
        .into_iter()
        .map(str::to_owned)
        .collect();
    let ids: BTreeSet<&str> = ids.iter().map(String::as_str).collect();
    if let Some(Value::Array(rules)) = policy.get_mut("rules") {
        rules.retain(|rule| !is_music_rule(rule, &ids));
        for rule in rules {
            if let Some(Value::Array(types)) = rule.get_mut("media_types") {
                types.retain(|kind| !is_music(kind));
            }
        }
    }
    if let Some(Value::Array(categories)) = policy.get_mut("categories") {
        categories.retain(|category| !is_music(&category["media_type"]));
    }
    if let Some(Value::Object(fallbacks)) = policy.get_mut("fallbacks") {
        fallbacks.shift_remove(MUSIC);
    }
    if let Some(Value::Object(aliases)) = policy.get_mut("field_aliases") {
        aliases.retain(|field, _| !field.starts_with(MUSIC_FIELD));
    }
}

/// 状态包里的全部策略：活动策略与历史。
fn policies(state: &Value) -> impl Iterator<Item = &Map<String, Value>> {
    let history = state["history"].as_array().into_iter().flatten();
    std::iter::once(&state["active"])
        .chain(history)
        .filter_map(Value::as_object)
}

fn each_policy(state: &mut Value, mut edit: impl FnMut(bool, &mut Map<String, Value>)) {
    if let Some(Value::Object(active)) = state.get_mut("active") {
        edit(true, active);
    }
    if let Some(Value::Array(history)) = state.get_mut("history") {
        for policy in history.iter_mut().filter_map(Value::as_object_mut) {
            edit(false, policy);
        }
    }
}

/// 去掉状态包中各策略的音乐部分。
#[must_use]
pub fn without_music(state: &Value) -> Value {
    let mut state = state.clone();
    each_policy(&mut state, |_, policy| strip(policy));
    state
}

fn list<'a>(policy: &'a mut Map<String, Value>, key: &str) -> Option<&'a mut Vec<Value>> {
    policy.get_mut(key)?.as_array_mut()
}

/// 把 `saved` 的音乐部分并入 `policy`；标识已被占用的不并。
fn merge(policy: &mut Map<String, Value>, saved: &Map<String, Value>) {
    let ids = music_categories(saved);
    let empty = Vec::new();
    let items = |key: &str| saved.get(key).and_then(Value::as_array).unwrap_or(&empty);
    if let Some(categories) = list(policy, "categories") {
        for category in items("categories") {
            if is_music(&category["media_type"])
                && !categories.iter().any(|item| item["id"] == category["id"])
            {
                categories.push(category.clone());
            }
        }
    }
    if let Some(rules) = list(policy, "rules") {
        for rule in items("rules") {
            let current = rules.iter().position(|item| item["id"] == rule["id"]);
            if is_music_rule(rule, &ids) {
                if current.is_none() {
                    let mut rule = rule.clone();
                    // 优先级不能重复：原来的号被新规则占用时排到最后。
                    if rules
                        .iter()
                        .any(|item| item["priority"] == rule["priority"])
                    {
                        let last = rules.iter().filter_map(|item| item["priority"].as_i64());
                        rule["priority"] = last.max().map_or(0, |last| last + 1).into();
                    }
                    rules.push(rule);
                }
                continue;
            }
            // 同时适用于音乐的规则：没有改过适用类型时补回来。
            let Some(types) = rule["media_types"].as_array() else {
                continue;
            };
            let video: Vec<_> = types.iter().filter(|kind| !is_music(kind)).collect();
            if video.len() < types.len()
                && let Some(index) = current
                && rules[index]["media_types"]
                    .as_array()
                    .is_some_and(|kept| kept.iter().collect::<Vec<_>>() == video)
            {
                rules[index]["media_types"] = Value::Array(types.clone());
            }
        }
    }
    if let (Some(Value::Object(fallbacks)), Some(fallback)) = (
        policy.get_mut("fallbacks"),
        saved.get("fallbacks").and_then(|all| all.get(MUSIC)),
    ) {
        fallbacks.insert(MUSIC.to_owned(), fallback.clone());
    }
    if let (Some(Value::Object(aliases)), Some(Value::Object(old))) =
        (policy.get_mut("field_aliases"), saved.get("field_aliases"))
    {
        for (field, values) in old {
            if field.starts_with(MUSIC_FIELD) && !aliases.contains_key(field) {
                aliases.insert(field.clone(), values.clone());
            }
        }
    }
}

/// 发布前把数据库原值 `saved` 中的音乐部分并入新的状态包：活动策略取原来的活动策略，历史按 revision 对应。
#[must_use]
pub fn restore_music(state: &Value, saved: &Value) -> Value {
    let mut state = state.clone();
    each_policy(&mut state, |active, policy| {
        let source = if active {
            saved["active"].as_object()
        } else {
            policies(saved).find(|old| old.get("revision") == policy.get("revision"))
        };
        if let Some(source) = source {
            merge(policy, source);
        }
    });
    state
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::model::{PolicyState, to_value};
    use crate::validation::validate;

    /// 官方版 v3.3.9 全新安装后保存的策略状态包。
    fn official() -> Value {
        serde_json::from_str(include_str!("../tests/data/official_policy.json")).unwrap()
    }

    #[test]
    fn official_policy_loads_without_music_and_survives_publishing() {
        let saved = official();
        assert!(PolicyState::parse(&saved).is_err(), "原样解析应当不被接受");
        let state = crate::store::decode(&saved).unwrap().unwrap();
        assert!(validate(&state.active, &[]).valid);
        let visible = to_value(&state);
        assert!(!visible.to_string().contains("music."));
        // 没有改动时发布，写回的内容与官方版原来的一样。
        assert_eq!(restore_music(&visible, &saved), saved);
    }

    #[test]
    fn edits_keep_the_music_part() {
        let mut saved = official();
        // 一条同时适用于电影与音乐的规则。
        saved["active"]["rules"][0]["media_types"] = json!(["电影", "音乐"]);
        let mut next = without_music(&saved);
        assert_eq!(next["active"]["rules"][0]["media_types"], json!(["电影"]));
        next["history"] = json!([next["active"].clone()]);
        next["active"]["revision"] = json!(2);
        let rules = next["active"]["rules"].as_array_mut().unwrap();
        let mut added = rules[1].clone();
        added["id"] = json!("custom");
        let taken = saved["active"]["rules"]
            .as_array()
            .unwrap()
            .iter()
            .find(|rule| rule["media_types"] == json!(["音乐"]))
            .unwrap();
        added["priority"] = taken["priority"].clone();
        rules.push(added);

        let stored = restore_music(&next, &saved);
        let active = stored["active"].as_object().unwrap();
        assert_eq!(
            music_categories(active),
            music_categories(saved["active"].as_object().unwrap())
        );
        assert_eq!(active["fallbacks"], saved["active"]["fallbacks"]);
        let rules = active["rules"].as_array().unwrap();
        assert_eq!(rules[0]["media_types"], json!(["电影", "音乐"]));
        assert_eq!(
            rules.len(),
            saved["active"]["rules"].as_array().unwrap().len() + 1
        );
        let priorities: BTreeSet<_> = rules.iter().map(|rule| rule["priority"].as_i64()).collect();
        assert_eq!(priorities.len(), rules.len(), "优先级不重复");
        // 旧版本进了历史，音乐部分按 revision 一并留住。
        assert_eq!(
            stored["history"][0]["fallbacks"],
            saved["active"]["fallbacks"]
        );
        assert!(crate::store::decode(&stored).unwrap().is_some());
    }
}
