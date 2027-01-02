//! 过滤规则与规则组的写入（Python `app/application/filtering.py` 的 `FilterRuleService` 与
//! `app/application/rules.py` 的 `AsyncRuleGroupMutationService`）。
//!
//! 规则定义、全局搜索与订阅设置、默认订阅配置和全部订阅中的规则组引用在同一个事务里改写：改名级联、删除清理、
//! 已不存在的名称一并剔除。写入前核对读取时的快照，已被其他请求修改时拒绝，不覆盖新值。
//!
//! Python 版的已知问题照搬：快照按模型导出（丢弃空值与未知字段），库中的规则配置带有这些字段时与快照不等，
//! 一律报“已被其他请求修改”。

use std::sync::OnceLock;

use jiff::Timestamp;
use mp_auth::lax::py_truthy;
use mp_config::{PyValue, parse_py_float, py_strip};
use mp_subscribe::SubscriptionPatch;
use regex::Regex;
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::AppState;
use crate::config_schema::{error_text, is_builtin_rule};
use crate::config_write::WriteError;
use crate::json::py_eq;
use crate::response::{ApiError, ValidationIssue};
use crate::routes::rule::{
    CUSTOM_RULE_FIELDS, RULE_GROUP_FIELDS, extract_rule_tokens, group_usages, parse_rule_string,
    serialize_group,
};
use crate::routes::system::system_config;
use crate::store::ConfigTx;

/// 规则组定义的系统配置键。
pub const GROUPS_KEY: &str = "UserFilterRuleGroups";
/// 自定义规则的系统配置键。
const CUSTOM_KEY: &str = "CustomFilterRules";
/// 直接保存规则组名称列表的系统配置。
const LIST_KEYS: [&str; 3] = [
    "SearchFilterRuleGroups",
    "SubscribeFilterRuleGroups",
    "BestVersionFilterRuleGroups",
];
/// `filter_groups` 字段保存规则组名称列表的系统配置。
const DEFAULT_KEYS: [&str; 2] = ["DefaultMovieSubscribeConfig", "DefaultTvSubscribeConfig"];

type Fields = Map<String, Value>;

// ---------------------------------------------------------------------------
// 规则定义与引用的事务
// ---------------------------------------------------------------------------

/// 一次规则写入：目标定义与读取时的快照。
#[derive(Debug, Default)]
pub(crate) struct RuleMutation {
    groups: Vec<Value>,
    expected_groups: Vec<Value>,
    /// 自定义规则的 `(目标, 快照)`。
    custom: Option<(Vec<Value>, Vec<Value>)>,
    previous_name: Option<String>,
    current_name: Option<String>,
}

impl RuleMutation {
    /// 只改规则组定义。
    pub(crate) fn groups(groups: Vec<Value>, expected: Vec<Value>) -> Self {
        Self {
            groups,
            expected_groups: expected,
            ..Self::default()
        }
    }

    fn with_custom(mut self, custom: Vec<Value>, expected: Vec<Value>) -> Self {
        self.custom = Some((custom, expected));
        self
    }

    /// 引用按 `previous` 映射为 `current`；`current` 为 `None` 时删除引用。
    fn renamed(mut self, previous: &str, current: Option<&str>) -> Self {
        self.previous_name = Some(previous.to_owned());
        self.current_name = current.map(str::to_owned);
        self
    }

    /// 映射一组引用名称，剔除已不存在的名称并去重。
    fn map_names(&self, names: &Value) -> Value {
        let mut out: Vec<String> = Vec::new();
        for raw in names.as_array().into_iter().flatten() {
            let mut name = PyValue::from_json(raw).py_str();
            if self.previous_name.as_ref() == Some(&name) {
                match &self.current_name {
                    Some(current) => name.clone_from(current),
                    None => continue,
                }
            }
            let valid = self
                .groups
                .iter()
                .any(|group| !name.is_empty() && group["name"] == name.as_str());
            if valid && !out.contains(&name) {
                out.push(name);
            }
        }
        json!(out)
    }
}

/// Python 的 `value or default`。
fn or_else(value: &Value, default: Value) -> Value {
    if py_truthy(value) {
        value.clone()
    } else {
        default
    }
}

/// 核对快照后写入一项定义；与目标相同时不写。
async fn stage_definitions(
    tx: &mut ConfigTx,
    key: &str,
    label: &str,
    target: &[Value],
    expected: &[Value],
) -> Result<(), WriteError> {
    let current = tx.lock(key).await?.value;
    let target = Value::Array(target.to_vec());
    let unchanged = py_eq(&current, &target);
    let expected = Value::Array(expected.to_vec());
    if !unchanged && !py_eq(&or_else(&current, json!([])), &expected) {
        return Err(WriteError::Conflict(format!(
            "{label}已被其他请求修改，请重新读取后再试"
        )));
    }
    if !unchanged {
        tx.set(key, &target).await?;
    }
    Ok(())
}

/// 原子保存规则定义并重写全部引用，返回引用变化（`global_settings` 与 `subscribes`）。
pub(crate) async fn apply(
    pool: &PgPool,
    mutation: RuleMutation,
    now: Timestamp,
) -> Result<Value, WriteError> {
    let mut tx = ConfigTx::begin(pool).await?;
    let mut settings = Map::new();
    stage_definitions(
        &mut tx,
        GROUPS_KEY,
        "规则组",
        &mutation.groups,
        &mutation.expected_groups,
    )
    .await?;
    if let Some((custom, expected)) = &mutation.custom {
        stage_definitions(&mut tx, CUSTOM_KEY, "自定义规则", custom, expected).await?;
    }
    for key in LIST_KEYS {
        let current = tx.lock(key).await?.value;
        let updated = mutation.map_names(&current);
        if !py_eq(&updated, &or_else(&current, json!([]))) {
            tx.set(key, &updated).await?;
            settings.insert(key.to_owned(), updated);
        }
    }
    for key in DEFAULT_KEYS {
        let current = tx.lock(key).await?.value;
        let mut config = current.as_object().cloned().unwrap_or_default();
        let groups = config.get("filter_groups").cloned().unwrap_or_default();
        let updated = mutation.map_names(&groups);
        if !py_eq(&updated, &or_else(&groups, json!([]))) {
            config.insert("filter_groups".to_owned(), updated);
        }
        let config = Value::Object(config);
        if !py_eq(&config, &or_else(&current, json!({}))) {
            tx.set(key, &config).await?;
            settings.insert(key.to_owned(), config);
        }
    }
    let mut subscribes = Vec::new();
    let subscriptions = mp_subscribe::repository::list_for_reference_rewrite(tx.connection())
        .await
        .map_err(|error| ApiError::internal(&error))?;
    for subscription in subscriptions {
        let current = subscription.filter_groups.as_ref().unwrap_or(&Value::Null);
        let updated = mutation.map_names(current);
        if py_eq(&updated, &or_else(current, json!([]))) {
            continue;
        }
        let patch = SubscriptionPatch::new(Map::from_iter([(
            "filter_groups".to_owned(),
            updated.clone(),
        )]))
        .map_err(|error| ApiError::internal(&error))?;
        mp_subscribe::repository::stage_update(tx.connection(), &subscription, &patch, now)
            .await
            .map_err(|error| ApiError::internal(&error))?;
        subscribes.push(json!({
            "subscribe_id": subscription.id,
            "name": subscription.name,
            "season": subscription.season,
            "filter_groups": updated,
        }));
    }
    tx.commit().await?;
    Ok(json!({ "global_settings": settings, "subscribes": subscribes }))
}

// ---------------------------------------------------------------------------
// 读取
// ---------------------------------------------------------------------------

/// 按字段全为 `Optional[str]` 的模型解析：丢弃空值与未知字段；字段类型不对时为 pydantic 错误文本。
fn models(value: &Value, title: &str, fields: &[&str]) -> Result<Vec<Fields>, WriteError> {
    let mut out = Vec::new();
    for item in value.as_array().into_iter().flatten() {
        let Value::Object(object) = item else {
            return Err(ApiError::internal(&"过滤规则配置项不是对象").into());
        };
        let mut model = Map::new();
        let mut issues = Vec::new();
        for field in fields {
            match object.get(*field) {
                None | Some(Value::Null) => {}
                Some(text @ Value::String(_)) => {
                    model.insert((*field).to_owned(), text.clone());
                }
                Some(_) => issues.push(ValidationIssue::new(
                    &[*field],
                    "Input should be a valid string",
                    "string_type",
                )),
            }
        }
        if !issues.is_empty() {
            return Err(WriteError::Invalid(error_text(title, &issues)));
        }
        out.push(model);
    }
    Ok(out)
}

async fn custom_rules(state: &AppState) -> Result<Vec<Fields>, WriteError> {
    let value = system_config(&*state.auth()?, CUSTOM_KEY).await?;
    models(&value, "CustomRule", CUSTOM_RULE_FIELDS)
}

async fn rule_groups(state: &AppState) -> Result<Vec<Fields>, WriteError> {
    let value = system_config(&*state.auth()?, GROUPS_KEY).await?;
    models(&value, "FilterRuleGroup", RULE_GROUP_FIELDS)
}

fn text<'a>(fields: &'a Fields, name: &str) -> Option<&'a str> {
    fields.get(name).and_then(Value::as_str)
}

fn filled<'a>(fields: &'a Fields, name: &str) -> Option<&'a str> {
    text(fields, name).filter(|value| !value.is_empty())
}

fn values(items: &[Fields]) -> Vec<Value> {
    items.iter().cloned().map(Value::Object).collect()
}

/// 引用了某条规则的规则组名称（按名称排序）。
fn referencing_groups(groups: &[Fields], rule_id: &str) -> Vec<String> {
    let mut names: Vec<String> = groups
        .iter()
        .filter_map(|group| {
            let name = filled(group, "name")?;
            let tokens = extract_rule_tokens(filled(group, "rule_string")?);
            tokens
                .iter()
                .any(|token| token == rule_id)
                .then(|| name.to_owned())
        })
        .collect();
    names.sort();
    names
}

fn serialize_custom(rule: &Fields, references: &[String]) -> Value {
    let mut out = rule.clone();
    out.insert("source".to_owned(), json!("custom"));
    out.insert("referenced_by_rule_groups".to_owned(), json!(references));
    Value::Object(out)
}

// ---------------------------------------------------------------------------
// 校验
// ---------------------------------------------------------------------------

/// 去掉首尾空白，空串视为未填。
fn trimmed(value: Option<&str>) -> Option<&str> {
    value.map(py_strip).filter(|value| !value.is_empty())
}

fn numeric_range(field: &str, value: Option<&str>) -> Result<Option<String>, String> {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    let Some(value) = trimmed(value) else {
        return Ok(None);
    };
    let pattern = PATTERN.get_or_init(|| {
        Regex::new(r"^\d+(?:\.\d+)?(?:\s*-\s*\d+(?:\.\d+)?)?$").expect("固定的正则合法")
    });
    if !pattern.is_match(value) {
        return Err(format!(
            "{field} 格式无效，支持 '1000' 或 '1000-5000' 这类数字区间格式"
        ));
    }
    let bounds: Vec<f64> = value
        .split('-')
        .map(|part| parse_py_float(part).unwrap_or_default())
        .collect();
    if let [start, end] = bounds[..]
        && start > end
    {
        return Err(format!("{field} 区间起始值不能大于结束值"));
    }
    Ok(Some(value.to_owned()))
}

fn seeders(value: Option<&str>) -> Result<Option<String>, String> {
    match trimmed(value) {
        None => Ok(None),
        Some(value) => match mp_filter::parse_seeders(value) {
            Ok(_) => Ok(Some(value.to_owned())),
            Err(error) => Err(format!("seeders 格式无效: {error}")),
        },
    }
}

/// 只保留有值的字段（`model_dump(exclude_none=True)`）。
fn model<const N: usize>(fields: [(&str, Option<String>); N]) -> Fields {
    fields
        .into_iter()
        .filter_map(|(name, value)| Some((name.to_owned(), Value::String(value?))))
        .collect()
}

/// 校验并规范化一条自定义规则（Python `normalize_custom_rule`）。`original` 为修改前的标识。
fn normalize_custom(
    input: &Fields,
    existing: &[Fields],
    original: Option<&str>,
) -> Result<Fields, String> {
    let id = trimmed(text(input, "rule_id")).ok_or("rule_id 不能为空")?;
    let name = trimmed(text(input, "name")).ok_or("name 不能为空")?;
    if !id.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        return Err("rule_id 仅支持英文字母和数字".to_owned());
    }
    if is_builtin_rule(id) && Some(id) != original {
        return Err(format!("rule_id '{id}' 与内置规则冲突，不能覆盖内置规则"));
    }
    for rule in existing {
        if original.is_some() && text(rule, "id") == original {
            continue;
        }
        // Python 用 `!= None` 比较：没有标识的损坏项在新增时不参与名称查重。
        if original.is_none() && text(rule, "id").is_none() {
            continue;
        }
        if text(rule, "id") == Some(id) {
            return Err(format!("rule_id '{id}' 已存在"));
        }
        if text(rule, "name") == Some(name) {
            return Err(format!("规则名称 '{name}' 已存在"));
        }
    }
    let optional = |field: &str| trimmed(text(input, field)).map(str::to_owned);
    Ok(model([
        ("id", Some(id.to_owned())),
        ("name", Some(name.to_owned())),
        ("include", optional("include")),
        ("exclude", optional("exclude")),
        (
            "size_range",
            numeric_range("size_range", text(input, "size_range"))?,
        ),
        ("seeders", seeders(text(input, "seeders"))?),
        (
            "publish_time",
            numeric_range("publish_time", text(input, "publish_time"))?,
        ),
    ]))
}

fn media_type(value: Option<&str>) -> Result<Option<String>, String> {
    let Some(value) = trimmed(value) else {
        return Ok(None);
    };
    match value.to_lowercase().as_str() {
        "movie" | "film" | "电影" => Ok(Some("电影".to_owned())),
        "tv" | "series" | "show" | "电视剧" => Ok(Some("电视剧".to_owned())),
        _ => Err("media_type 仅支持 '电影'、'电视剧'、'movie' 或 'tv'".to_owned()),
    }
}

/// 校验并规范化一个规则组（Python `normalize_rule_group`），返回规则组与规则串解析结果。
fn normalize_group(
    input: &Fields,
    existing: &[Fields],
    custom: &[Fields],
    original: Option<&str>,
) -> Result<(Fields, Value), String> {
    let name = trimmed(text(input, "name")).ok_or("规则组名称不能为空")?;
    if Some(name) != original
        && existing
            .iter()
            .any(|group| text(group, "name") == Some(name))
    {
        return Err(format!("规则组名称 '{name}' 已存在"));
    }
    let media_type = media_type(text(input, "media_type"))?;
    let category = trimmed(text(input, "category")).map(str::to_owned);
    if category.is_some() && media_type.is_none() {
        return Err("设置 category 时必须同时设置 media_type".to_owned());
    }
    let rule_string = trimmed(text(input, "rule_string")).ok_or("rule_string 不能为空")?;
    let parsed = parse_rule_string(rule_string)?;
    let mut unknown: Vec<String> = extract_rule_tokens(rule_string)
        .into_iter()
        .filter(|token| {
            !is_builtin_rule(token)
                && !custom
                    .iter()
                    .any(|rule| text(rule, "id") == Some(token.as_str()))
        })
        .collect();
    if !unknown.is_empty() {
        unknown.sort();
        return Err(format!(
            "rule_string 引用了不存在的规则: {}",
            unknown.join(", ")
        ));
    }
    let group = model([
        ("name", Some(name.to_owned())),
        (
            "rule_string",
            parsed["rule_string"].as_str().map(str::to_owned),
        ),
        ("media_type", media_type),
        ("category", category),
    ]);
    Ok((group, parsed))
}

/// 校验重排列表：完整、不重复且基于未过期的顺序（Python `_validate_reorder`）。
fn check_reorder(
    label: &str,
    current: &[String],
    requested: &[String],
    expected: Option<&[String]>,
) -> Result<(), String> {
    use std::collections::HashSet;
    if requested.iter().any(|name| py_strip(name).is_empty()) {
        return Err(format!("{label}顺序不能包含空名称"));
    }
    let names: HashSet<&String> = requested.iter().collect();
    if names.len() != requested.len() {
        return Err(format!("{label}顺序不能包含重复名称"));
    }
    if names != current.iter().collect() {
        return Err(format!("{label}集合已变化，请重新读取后再试"));
    }
    if expected.is_some_and(|expected| current != expected && current != requested) {
        return Err(format!("{label}顺序已被其他请求修改，请重新读取后再试"));
    }
    Ok(())
}

/// 按请求的顺序重排；`field` 为名称字段，有重复名称的损坏配置取最后一项（与 Python 字典相同）。
fn reordered(items: &[Fields], field: &str, order: &[String]) -> Vec<Fields> {
    order
        .iter()
        .filter_map(|name| {
            items
                .iter()
                .rev()
                .find(|item| text(item, field) == Some(name))
                .cloned()
        })
        .collect()
}

/// 把规则串里的完整规则标识换成新标识，不动只是包含它的其他标识。
fn replace_rule_id(rule_string: &str, old: &str, new: &str) -> String {
    let word = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric());
    let mut out = String::with_capacity(rule_string.len());
    let mut rest = rule_string;
    let mut previous = None;
    while let Some(c) = rest.chars().next() {
        if !old.is_empty()
            && !word(previous)
            && let Some(after) = rest.strip_prefix(old)
            && !word(after.chars().next())
        {
            out.push_str(new);
            previous = old.chars().next_back();
            rest = after;
            continue;
        }
        out.push(c);
        previous = Some(c);
        rest = &rest[c.len_utf8()..];
    }
    out
}

// ---------------------------------------------------------------------------
// 自定义规则
// ---------------------------------------------------------------------------

/// 核对两份快照后保存自定义规则，再发布变更。
async fn save_custom(
    state: &AppState,
    expected: &[Fields],
    rules: &[Fields],
) -> Result<(), WriteError> {
    let groups = values(&rule_groups(state).await?);
    let definitions = values(rules);
    commit(
        state,
        RuleMutation::groups(groups.clone(), groups)
            .with_custom(definitions.clone(), values(expected)),
    )
    .await?;
    publish(state, CUSTOM_KEY, definitions).await
}

async fn commit(state: &AppState, mutation: RuleMutation) -> Result<Value, WriteError> {
    let now = state.subscriptions().clock.now();
    apply(state.auth()?.pool(), mutation, now).await
}

async fn publish(state: &AppState, key: &str, definitions: Vec<Value>) -> Result<(), WriteError> {
    Ok(state
        .publish_config_changed([key], Value::Array(definitions))
        .await?)
}

/// 新增自定义规则。
pub(crate) async fn add_custom(state: AppState, input: Fields) -> Result<Value, WriteError> {
    let rules = custom_rules(&state).await?;
    let rule = normalize_custom(&input, &rules, None)?;
    let mut updated = rules.clone();
    updated.push(rule.clone());
    save_custom(&state, &rules, &updated).await?;
    let id = text(&rule, "id").unwrap_or_default();
    Ok(json!({
        "message": format!("已新增自定义过滤规则 {id}"),
        "custom_rule": serialize_custom(&rule, &[]),
        "count": updated.len(),
    }))
}

fn names(items: &[Fields], field: &str) -> Vec<String> {
    items
        .iter()
        .filter_map(|item| filled(item, field).map(str::to_owned))
        .collect()
}

fn string_list(input: &Fields, field: &str) -> Option<Vec<String>> {
    Some(
        input
            .get(field)?
            .as_array()?
            .iter()
            .filter_map(|item| item.as_str().map(str::to_owned))
            .collect(),
    )
}

/// 调整自定义规则顺序。
pub(crate) async fn reorder_custom(state: AppState, input: Fields) -> Result<Value, WriteError> {
    let requested = string_list(&input, "rule_ids").unwrap_or_default();
    let rules = custom_rules(&state).await?;
    let current = names(&rules, "id");
    if current.len() != rules.len() {
        return Err(WriteError::Invalid(
            "自定义规则存在缺少 ID 的损坏项，不能调整顺序".to_owned(),
        ));
    }
    let expected = string_list(&input, "expected_rule_ids");
    check_reorder("自定义规则", &current, &requested, expected.as_deref())?;
    save_custom(&state, &rules, &reordered(&rules, "id", &requested)).await?;
    Ok(json!({
        "message": "已调整自定义过滤规则顺序",
        "count": requested.len(),
        "rule_ids": requested,
    }))
}

/// 未提交（或为 `null`）的字段沿用当前值；空串表示清空。
fn merged(input: &Fields, current: &Fields, fields: &[&str]) -> Fields {
    fields
        .iter()
        .filter_map(|field| {
            let value = input
                .get(*field)
                .filter(|value| !value.is_null())
                .or_else(|| current.get(*field))?;
            Some(((*field).to_owned(), value.clone()))
        })
        .collect()
}

/// 修改自定义规则；改标识时在同一事务里改写引用它的规则串。
pub(crate) async fn update_custom(
    state: AppState,
    current_id: String,
    input: Fields,
) -> Result<Value, WriteError> {
    let rules = custom_rules(&state).await?;
    let current = rules
        .iter()
        .find(|rule| text(rule, "id") == Some(current_id.as_str()))
        .ok_or_else(|| format!("自定义过滤规则 '{current_id}' 不存在"))?;
    if !current.contains_key("name") {
        return Err(WriteError::Invalid(
            "自定义过滤规则缺少 id 或 name".to_owned(),
        ));
    }
    let mut submitted = merged(
        &input,
        current,
        &[
            "name",
            "include",
            "exclude",
            "size_range",
            "seeders",
            "publish_time",
        ],
    );
    let new_id = filled(&input, "new_rule_id").unwrap_or(&current_id);
    submitted.insert("rule_id".to_owned(), json!(new_id));
    let rule = normalize_custom(&submitted, &rules, Some(&current_id))?;
    let id = text(&rule, "id").unwrap_or_default().to_owned();
    let updated: Vec<Fields> = rules
        .iter()
        .map(|item| {
            if text(item, "id") == Some(current_id.as_str()) {
                rule.clone()
            } else {
                item.clone()
            }
        })
        .collect();
    let groups = rule_groups(&state).await?;
    let mut updated_groups = groups.clone();
    let mut renamed = Vec::new();
    if id == current_id {
        save_custom(&state, &rules, &updated).await?;
    } else {
        for group in &mut updated_groups {
            let before = text(group, "rule_string").unwrap_or_default();
            let after = replace_rule_id(before, &current_id, &id);
            if after != before {
                renamed.push(text(group, "name").unwrap_or_default().to_owned());
                group.insert("rule_string".to_owned(), json!(after));
            }
        }
        let definitions = values(&updated);
        let group_definitions = values(&updated_groups);
        commit(
            &state,
            RuleMutation::groups(group_definitions.clone(), values(&groups))
                .with_custom(definitions.clone(), values(&rules)),
        )
        .await?;
        publish(&state, CUSTOM_KEY, definitions).await?;
        publish(&state, GROUPS_KEY, group_definitions).await?;
    }
    let references = referencing_groups(&updated_groups, &id);
    Ok(json!({
        "message": format!("已更新自定义过滤规则 {id}"),
        "custom_rule": serialize_custom(&rule, &references),
        "rule_groups_updated_for_rule_id_rename": renamed,
    }))
}

/// 删除没有被规则组引用的自定义规则。
pub(crate) async fn delete_custom(state: AppState, id: String) -> Result<Value, WriteError> {
    let rules = custom_rules(&state).await?;
    if !rules
        .iter()
        .any(|rule| text(rule, "id") == Some(id.as_str()))
    {
        return Err(WriteError::Invalid(format!("自定义过滤规则 '{id}' 不存在")));
    }
    let references = referencing_groups(&rule_groups(&state).await?, &id);
    if !references.is_empty() {
        return Err(WriteError::Invalid(format!(
            "自定义过滤规则 '{id}' 仍被规则组引用: {}",
            references.join(", ")
        )));
    }
    let remaining: Vec<Fields> = rules
        .iter()
        .filter(|rule| text(rule, "id") != Some(id.as_str()))
        .cloned()
        .collect();
    save_custom(&state, &rules, &remaining).await?;
    Ok(json!({
        "message": format!("已删除自定义过滤规则 {id}"),
        "count": remaining.len(),
    }))
}

// ---------------------------------------------------------------------------
// 规则组
// ---------------------------------------------------------------------------

async fn serialized_group(
    state: &AppState,
    group: &Fields,
    name: &str,
) -> Result<Value, WriteError> {
    let usage = group_usages(state, &[name.to_owned()]).await?;
    Ok(serialize_group(group.clone(), &usage))
}

/// 新增规则组。
pub(crate) async fn add_group(state: AppState, input: Fields) -> Result<Value, WriteError> {
    let groups = rule_groups(&state).await?;
    let custom = custom_rules(&state).await?;
    let (group, parsed) = normalize_group(&input, &groups, &custom, None)?;
    let name = text(&group, "name").unwrap_or_default();
    let expected = values(&groups);
    let mut definitions = expected.clone();
    definitions.push(Value::Object(group.clone()));
    commit(&state, RuleMutation::groups(definitions.clone(), expected)).await?;
    let count = definitions.len();
    publish(&state, GROUPS_KEY, definitions).await?;
    Ok(json!({
        "message": format!("已新增规则组 {name}"),
        "rule_group": serialized_group(&state, &group, name).await?,
        "parsed": parsed,
        "count": count,
    }))
}

/// 调整规则组顺序。
pub(crate) async fn reorder_groups(state: AppState, input: Fields) -> Result<Value, WriteError> {
    let requested = string_list(&input, "group_names").unwrap_or_default();
    let groups = rule_groups(&state).await?;
    let current = names(&groups, "name");
    if current.len() != groups.len() {
        return Err(WriteError::Invalid(
            "规则组存在缺少名称的损坏项，不能调整顺序".to_owned(),
        ));
    }
    let expected = string_list(&input, "expected_group_names");
    check_reorder("规则组", &current, &requested, expected.as_deref())?;
    let definitions = values(&reordered(&groups, "name", &requested));
    commit(
        &state,
        RuleMutation::groups(definitions.clone(), values(&groups)),
    )
    .await?;
    publish(&state, GROUPS_KEY, definitions).await?;
    Ok(json!({
        "message": "已调整过滤规则组顺序",
        "count": requested.len(),
        "group_names": requested,
    }))
}

/// 修改规则组；改名时全局设置与订阅里的引用一并改写。
pub(crate) async fn update_group(
    state: AppState,
    current_name: String,
    input: Fields,
) -> Result<Value, WriteError> {
    let groups = rule_groups(&state).await?;
    let current = groups
        .iter()
        .find(|group| text(group, "name") == Some(current_name.as_str()))
        .ok_or_else(|| format!("规则组 '{current_name}' 不存在"))?;
    let custom = custom_rules(&state).await?;
    let mut submitted = merged(&input, current, &["rule_string", "media_type", "category"]);
    let new_name = filled(&input, "new_name").unwrap_or(&current_name);
    submitted.insert("name".to_owned(), json!(new_name));
    let (group, parsed) = normalize_group(&submitted, &groups, &custom, Some(&current_name))?;
    let name = text(&group, "name").unwrap_or_default();
    let definitions: Vec<Value> = groups
        .iter()
        .map(|item| {
            let item = if text(item, "name") == Some(current_name.as_str()) {
                &group
            } else {
                item
            };
            Value::Object(item.clone())
        })
        .collect();
    let references = commit(
        &state,
        RuleMutation::groups(definitions.clone(), values(&groups))
            .renamed(&current_name, Some(name)),
    )
    .await?;
    publish(&state, GROUPS_KEY, definitions).await?;
    Ok(json!({
        "message": format!("已更新规则组 {name}"),
        "rule_group": serialized_group(&state, &group, name).await?,
        "parsed": parsed,
        "reference_updates": references,
    }))
}

/// 删除规则组并清理全部引用。
pub(crate) async fn delete_group(state: AppState, name: String) -> Result<Value, WriteError> {
    let groups = rule_groups(&state).await?;
    let definitions: Vec<Value> = groups
        .iter()
        .filter(|group| text(group, "name") != Some(name.as_str()))
        .cloned()
        .map(Value::Object)
        .collect();
    if definitions.len() == groups.len() {
        return Err(WriteError::Invalid(format!("规则组 '{name}' 不存在")));
    }
    let count = definitions.len();
    let references = commit(
        &state,
        RuleMutation::groups(definitions.clone(), values(&groups)).renamed(&name, None),
    )
    .await?;
    publish(&state, GROUPS_KEY, definitions).await?;
    Ok(json!({
        "message": format!("已删除规则组 {name}"),
        "count": count,
        "reference_updates": references,
    }))
}

impl AppState {
    /// 规则组定义变更后，按新定义清理默认订阅配置与订阅里的悬空引用（Python 订阅链的
    /// `reconcile_rule_group_references`）。`value` 为变更事件携带的定义列表。
    ///
    /// # Errors
    ///
    /// 定义已被其他请求修改，或数据库错误。
    pub async fn reconcile_rule_groups(&self, value: &Value) -> Result<(), ApiError> {
        let definitions: Vec<Value> = value
            .as_array()
            .into_iter()
            .flatten()
            .filter(|group| group.is_object())
            .cloned()
            .collect();
        match commit(self, RuleMutation::groups(definitions.clone(), definitions)).await {
            Ok(_) => Ok(()),
            Err(WriteError::Internal(error)) => Err(error),
            Err(
                WriteError::Invalid(message)
                | WriteError::Conflict(message)
                | WriteError::Corrupt(message),
            ) => Err(ApiError::internal(&message)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rule_ids_are_replaced_as_whole_tokens() {
        let replace = |text: &str| replace_rule_id(text, "R1", "New");
        assert_eq!(
            replace("R1 & !R1 & R11 & AR1 > (R1|CNSUB)"),
            "New & !New & R11 & AR1 > (New|CNSUB)"
        );
        assert_eq!(replace("中R1文"), "中New文");
        assert_eq!(replace_rule_id("A", "", "New"), "A");
    }

    #[test]
    fn numeric_ranges() {
        let check = |value: &str| numeric_range("size_range", Some(value));
        assert_eq!(check(" 1.5 - 20 "), Ok(Some("1.5 - 20".to_owned())));
        assert_eq!(check("  "), Ok(None));
        assert!(check("20-1").is_err());
        assert!(check("1-").is_err());
        assert!(seeders(Some("-1")).is_err());
    }
}
