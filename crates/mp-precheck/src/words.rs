//! 识别词逐条试编译：自定义识别词、制作组、自定义占位符、内容变体、整理屏蔽词，以及订阅自带的识别词。

use mp_api::recognize::ParseConfig;
use mp_meta::{
    build_release_groups_pattern, calculate_episode_offset, custom_word_parts, split_variant_rule,
    try_compile_customization_regex, try_compile_release_group_regex, variant_pattern_error,
};
use mp_transfer_flow::files::{compile_exclude_word, exclude_words};
use serde_json::Value;
use sqlx::PgConnection;

use crate::dialect::{self, Engine};
use crate::reader::{Reader, describe, system_configs};
use crate::redact::Redactor;
use crate::report::{Finding, Item, Level};

pub const ITEM: (&str, &str) = ("words", "识别词");

const KEYS: [&str; 5] = [
    "CustomIdentifiers",
    "CustomReleaseGroups",
    "Customization",
    "ContentVariantRules",
    "TransferExcludeWords",
];

fn finding(level: Level, text: impl Into<String>, advice: impl Into<String>) -> Finding {
    Finding {
        level,
        text: text.into(),
        advice: Some(advice.into()),
    }
}

/// 一段正则在 Rust 版里能不能用；`error` 是正式代码试编译得到的错误。
pub(crate) fn regex_findings(
    part: &str,
    pattern: &str,
    error: Option<String>,
    engine: Engine,
) -> Vec<Finding> {
    if let Some(error) = error {
        let (reason, advice) = dialect::explain(&error, pattern);
        return vec![finding(
            Level::Action,
            format!("{part}写法不能用：{reason}"),
            advice,
        )];
    }
    dialect::notes(pattern, engine)
        .into_iter()
        .map(|note| {
            finding(
                Level::Review,
                format!("{part}{}", note.difference),
                note.advice,
            )
        })
        .collect()
}

/// 检查一条自定义识别词；没有问题时为空。
#[must_use]
pub fn check_custom_word(word: &str) -> Vec<Finding> {
    let parts = match custom_word_parts(word) {
        Ok(Some(parts)) => parts,
        Ok(None) => return Vec::new(),
        Err(reason) => {
            return vec![finding(
                Level::Action,
                reason,
                "改成「被替换词 => 替换词 && 前定位词 <> 后定位词 >> 集数偏移」的顺序，符号两边各留一个空格",
            )];
        }
    };
    let mut found = Vec::new();
    for (name, pattern) in &parts.patterns {
        let error = mp_meta::regex::Regex::new(pattern).err();
        let problems = regex_findings(
            name,
            pattern,
            error.map(|error| error.to_string()),
            Engine::Words,
        );
        // 合成的区间只在单独看都没问题时才有新信息。
        let combined = name.starts_with("前后");
        if !combined || found.is_empty() {
            found.extend(problems);
        }
    }
    if let Some(offset) = &parts.offset
        && calculate_episode_offset(offset, 1).is_none()
    {
        found.push(finding(
            Level::Action,
            "集数偏移算不出来",
            "只能用大写的 EP、整数、加减乘除和括号，乘号不能省略，例如 EP+12、EP*2-1",
        ));
    }
    if let Some(replacement) = &parts.replacement
        && let Some((_, pattern)) = parts.patterns.first()
        && let Some(difference) = dialect::replacement_note(pattern, replacement)
    {
        found.push(finding(
            Level::Review,
            format!("替换词{difference}"),
            "确认这条是否真的需要；需要就改正替换词，不需要就删掉",
        ));
    }
    found
}

/// 逐条检查一组识别词，返回检查过的条数。`label` 是出处，例如「自定义识别词」。
fn custom_words(item: &mut Item, redactor: &Redactor, label: &str, words: &[String]) -> usize {
    for (index, word) in words.iter().enumerate() {
        add(item, redactor, label, index, word, check_custom_word(word));
    }
    words.len()
}

/// 把一条规则的问题记进结果，带上出处、第几条与片段。
pub(crate) fn add(
    item: &mut Item,
    redactor: &Redactor,
    label: &str,
    index: usize,
    source: &str,
    findings: Vec<Finding>,
) {
    for found in findings {
        item.push(
            found.level,
            format!(
                "{label}第 {} 条{}：{}",
                index + 1,
                redactor.snippet(source),
                found.text
            ),
            found.advice.unwrap_or_default(),
        );
    }
}

fn release_groups(item: &mut Item, redactor: &Redactor, groups: &[String]) {
    let label = "自定义制作组";
    let mut broken = false;
    for (index, group) in groups.iter().enumerate() {
        let error = try_compile_release_group_regex(group).err();
        broken |= error.is_some();
        let error = error.map(|error| error.to_string());
        let found = regex_findings("", group, error, Engine::Words);
        add(item, redactor, label, index, group, found);
    }
    // 正式运行时与内置制作组拼成一整条正则，单条都对、拼起来仍可能太大或互相影响。
    let combined = build_release_groups_pattern(Some(groups));
    if broken {
        item.action(
            "只要有一条自定义制作组不能用，Rust 版就识别不出任何制作组，包括内置的",
            "先改好上面列出的制作组",
        );
    } else if try_compile_release_group_regex(&combined).is_err() {
        item.action(
            "自定义制作组单独看都能用，合在一起却不能用，Rust 版会识别不出任何制作组",
            "逐条减少自定义制作组，找出引起冲突的那条；常见原因是圆括号没有在同一条里配对",
        );
    }
}

fn customization(item: &mut Item, redactor: &Redactor, patterns: &[String]) {
    let label = "自定义占位符";
    let mut broken = false;
    for (index, pattern) in patterns.iter().enumerate() {
        let compiled = try_compile_customization_regex(std::slice::from_ref(pattern));
        let error = compiled
            .and_then(Result::err)
            .map(|error| error.to_string());
        broken |= error.is_some();
        let found = regex_findings("", pattern, error, Engine::Words);
        add(item, redactor, label, index, pattern, found);
    }
    if broken {
        item.action(
            "只要有一条自定义占位符不能用，Rust 版的全部自定义占位符都不起作用",
            "先改好上面列出的占位符",
        );
    } else if matches!(try_compile_customization_regex(patterns), Some(Err(_))) {
        item.action(
            "自定义占位符单独看都能用，合在一起却不能用，Rust 版的全部自定义占位符都不起作用",
            "逐条减少自定义占位符，找出引起冲突的那条",
        );
    }
}

fn variants(item: &mut Item, redactor: &Redactor, rules: &[String]) {
    for (index, rule) in rules.iter().enumerate() {
        let Some((pattern, _)) = split_variant_rule(rule) else {
            continue;
        };
        let found = regex_findings("", pattern, variant_pattern_error(pattern), Engine::Rules);
        add(item, redactor, "内容变体规则", index, rule, found);
    }
}

fn excluded(item: &mut Item, redactor: &Redactor, words: &[String]) {
    for (index, word) in words.iter().enumerate() {
        let error = compile_exclude_word(word).err().map(|e| e.to_string());
        let found = regex_findings("", word, error, Engine::Rules);
        add(item, redactor, "整理屏蔽词", index, word, found);
    }
}

/// 保存的值不是列表也不是文本时，正式运行会当作没有设置。
pub(crate) fn wrong_shape(item: &mut Item, label: &str, value: &Value, text_allowed: bool) {
    let expected = value.is_null() || value.is_array() || (text_allowed && value.is_string());
    if !expected {
        item.action(
            format!("{label}保存的格式不对，Rust 版会当作没有设置"),
            "在 Python 版的设置页面打开这一项，重新保存一次",
        );
    }
}

async fn inspect(
    conn: &mut PgConnection,
    item: &mut Item,
    redactor: &Redactor,
) -> Result<(), sqlx::Error> {
    let configs = system_configs(conn, &KEYS).await?;
    configs.report_broken(item);
    let value = |key: &str| configs.get(key);
    for (key, label, text_allowed) in [
        ("CustomIdentifiers", "自定义识别词", false),
        ("CustomReleaseGroups", "自定义制作组", true),
        ("Customization", "自定义占位符", true),
        ("ContentVariantRules", "内容变体规则", true),
        ("TransferExcludeWords", "整理屏蔽词", false),
    ] {
        wrong_shape(item, label, value(key), text_allowed);
    }
    let parse = ParseConfig {
        custom_identifiers: value("CustomIdentifiers").clone(),
        custom_release_groups: value("CustomReleaseGroups").clone(),
        customization: value("Customization").clone(),
        content_variant_rules: value("ContentVariantRules").clone(),
    };
    let global = custom_words(item, redactor, "自定义识别词", &parse.identifier_items());
    let groups = parse.release_group_items();
    release_groups(item, redactor, &groups);
    let placeholders = parse.customization_items();
    customization(item, redactor, &placeholders);
    let variant_rules = parse.content_variant_items();
    variants(item, redactor, &variant_rules);
    let blocked = exclude_words(value("TransferExcludeWords"));
    excluded(item, redactor, &blocked);

    let subscriptions: Vec<(String, Option<i32>, String)> = sqlx::query_as(
        "SELECT name::text, season, custom_words::text FROM public.subscribe \
         WHERE custom_words IS NOT NULL AND custom_words <> '' ORDER BY id",
    )
    .fetch_all(conn)
    .await?;
    let mut own = 0;
    for (name, season, words) in &subscriptions {
        let words: Vec<String> = words.split('\n').map(str::to_owned).collect();
        let label = format!("订阅{}自带的识别词", subscription(redactor, name, *season));
        own += custom_words(item, redactor, &label, &words);
    }
    item.summary = format!(
        "查了自定义识别词 {global} 条、制作组 {} 条、占位符 {} 条、内容变体 {} 条、整理屏蔽词 {} 条，{} 个订阅自带的识别词 {own} 条",
        groups.len(),
        placeholders.len(),
        variant_rules.len(),
        blocked.len(),
        subscriptions.len(),
    );
    Ok(())
}

/// 订阅的名称与季号。
pub(crate) fn subscription(redactor: &Redactor, name: &str, season: Option<i32>) -> String {
    let season = season.map_or_else(String::new, |season| format!("第 {season} 季"));
    format!("{}{season}", redactor.snippet(name))
}

pub async fn check(reader: &mut Reader, redactor: &Redactor) -> Item {
    let mut item = Item::new(ITEM.0, ITEM.1);
    match reader.begin().await {
        Err(reason) => item.unknown(format!("没能读到识别词：{reason}"), ""),
        Ok(mut tx) => {
            if let Err(error) = inspect(&mut tx, &mut item, redactor).await {
                item.unknown(format!("没能查完识别词：{}", describe(&error)), "");
            }
            let _ = tx.rollback().await;
        }
    }
    item
}
