//! 过滤规则：自定义规则、规则组、默认订阅规则，以及每个订阅的包含、排除、质量、分辨率、特效。

use mp_filter::{
    check_publish_time, check_size_range, compile_rule_pattern, resolve_runtime_filter_pattern,
};
use mp_search::rules::{RuleSet, custom_rule};
use serde_json::Value;
use sqlx::PgConnection;

use crate::dialect::Engine;
use crate::reader::{Reader, describe, system_configs};
use crate::redact::Redactor;
use crate::report::{Finding, Item};
use crate::words::{regex_findings, subscription, wrong_shape};

pub const ITEM: (&str, &str) = ("rules", "过滤规则");

/// 订阅的附加过滤条件：字段与名称。
const EXTRA: [(&str, &str); 5] = [
    ("include", "包含"),
    ("exclude", "排除"),
    ("quality", "质量"),
    ("resolution", "分辨率"),
    ("effect", "特效"),
];

/// 默认订阅规则所在的配置。
const DEFAULTS: [(&str, &str); 3] = [
    ("SubscribeDefaultParams", "默认过滤规则"),
    ("DefaultMovieSubscribeConfig", "电影默认订阅规则"),
    ("DefaultTvSubscribeConfig", "电视剧默认订阅规则"),
];

/// 检查一条过滤规则里的正则；没有问题时为空。
#[must_use]
pub fn check_rule_pattern(pattern: &str) -> Vec<Finding> {
    let error = compile_rule_pattern(pattern).err();
    regex_findings(
        "",
        pattern,
        error.map(|error| error.to_string()),
        Engine::Rules,
    )
}

fn custom_rules(item: &mut Item, redactor: &Redactor, rules: &Value) -> usize {
    let rules = rules.as_array().map(Vec::as_slice).unwrap_or_default();
    for rule in rules {
        let (id, spec) = custom_rule(rule);
        if id.is_empty() {
            continue;
        }
        let name = rule["name"].as_str().unwrap_or(&id);
        for (field, patterns) in [("包含", &spec.includes), ("排除", &spec.excludes)] {
            for pattern in patterns {
                for found in check_rule_pattern(pattern) {
                    let (name, shown) = (redactor.snippet(name), redactor.snippet(pattern));
                    item.push(
                        found.level,
                        format!("自定义规则{name}的{field}条件{shown}：{}", found.text),
                        found.advice.unwrap_or_default(),
                    );
                }
            }
        }
        let mut wrong = |field: &str, value: &str, reason: &str, advice: &str| {
            item.action(
                format!(
                    "自定义规则{}的{field}{}{reason}",
                    redactor.snippet(name),
                    redactor.snippet(value)
                ),
                advice,
            );
        };
        if let Some(value) = &spec.size_range
            && !matches!(check_size_range(value), Ok(true))
        {
            wrong(
                "大小范围",
                value,
                "不是认识的写法，用到它的规则组选不出任何资源",
                "写成 1000-5000、>1000 或 <5000，单位是 MB",
            );
        }
        if let Some(value) = &spec.publish_time
            && check_publish_time(value).is_err()
        {
            wrong(
                "发布时间",
                value,
                "不是数字，用到它的规则组会整个失败",
                "写成分钟数，例如 60 或 60-1440",
            );
        }
        let seeders = match &rule["seeders"] {
            Value::Null => String::new(),
            Value::String(text) => text.clone(),
            other => other.to_string(),
        };
        if spec.seeders.is_none() && !matches!(seeders.trim(), "" | "0" | "false") {
            wrong(
                "最少做种人数",
                &seeders,
                "不是整数，Rust 版会忽略这个条件",
                "写成整数，例如 5",
            );
        }
    }
    rules.len()
}

fn groups(item: &mut Item, redactor: &Redactor, groups: &Value, rules: &Value) -> usize {
    let checked = RuleSet::new(groups, rules, None).check_groups();
    for (index, (name, error)) in checked.iter().enumerate() {
        if let Some(error) = error {
            item.action(
                format!(
                    "规则组第 {} 组{}不能用：{}",
                    index + 1,
                    redactor.snippet(name),
                    error.message
                ),
                "在规则组设置里改正；被引用的自定义规则删掉了的，要从规则组里一起去掉",
            );
        }
    }
    checked.len()
}

/// 一组附加过滤条件；`label` 是出处。返回有内容的条数。
fn extra(item: &mut Item, redactor: &Redactor, label: &str, fields: &[Option<&str>; 5]) -> usize {
    let mut checked = 0;
    for ((field, name), value) in EXTRA.iter().zip(fields) {
        let Some(value) = value.filter(|value| !value.is_empty()) else {
            continue;
        };
        checked += 1;
        // 界面上的短标签先展开成正则，与正式运行相同。
        let pattern =
            resolve_runtime_filter_pattern(field, Some(value)).unwrap_or_else(|| value.to_owned());
        for found in check_rule_pattern(&pattern) {
            item.push(
                found.level,
                format!(
                    "{label}的{name}条件{}：{}",
                    redactor.snippet(value),
                    found.text
                ),
                found.advice.unwrap_or_default(),
            );
        }
    }
    checked
}

type SubscriptionRow = (
    String,
    Option<i32>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

async fn inspect(
    conn: &mut PgConnection,
    item: &mut Item,
    redactor: &Redactor,
) -> Result<(), sqlx::Error> {
    let mut keys = vec!["CustomFilterRules", "UserFilterRuleGroups"];
    keys.extend(DEFAULTS.map(|(key, _)| key));
    let configs = system_configs(conn, &keys).await?;
    configs.report_broken(item);
    let rules = configs.get("CustomFilterRules");
    let saved_groups = configs.get("UserFilterRuleGroups");
    wrong_shape(item, "自定义规则", rules, false);
    wrong_shape(item, "规则组", saved_groups, false);
    let rule_count = custom_rules(item, redactor, rules);
    let group_count = groups(item, redactor, saved_groups, rules);
    let mut extra_count = 0;
    for (key, label) in DEFAULTS {
        let value = configs.get(key);
        let fields = EXTRA.map(|(field, _)| value[field].as_str());
        extra_count += extra(item, redactor, label, &fields);
    }
    let subscriptions: Vec<SubscriptionRow> = sqlx::query_as(
        "SELECT name::text, season, include::text, exclude::text, quality::text, \
         resolution::text, effect::text FROM public.subscribe ORDER BY id",
    )
    .fetch_all(conn)
    .await?;
    for (name, season, include, exclude, quality, resolution, effect) in &subscriptions {
        let label = format!("订阅{}", subscription(redactor, name, *season));
        let fields = [include, exclude, quality, resolution, effect].map(|v| v.as_deref());
        extra_count += extra(item, redactor, &label, &fields);
    }
    item.summary = format!(
        "查了自定义规则 {rule_count} 条、规则组 {group_count} 组，{} 个订阅与默认订阅规则里的过滤条件 {extra_count} 条",
        subscriptions.len()
    );
    Ok(())
}

pub async fn check(reader: &mut Reader, redactor: &Redactor) -> Item {
    let mut item = Item::new(ITEM.0, ITEM.1);
    match reader.begin().await {
        Err(reason) => item.unknown(format!("没能读到过滤规则：{reason}"), ""),
        Ok(mut tx) => {
            if let Err(error) = inspect(&mut tx, &mut item, redactor).await {
                item.unknown(format!("没能查完过滤规则：{}", describe(&error)), "");
            }
            let _ = tx.rollback().await;
        }
    }
    item
}
