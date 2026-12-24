//! 命名模板与通知模板试渲染。
//!
//! 用正式运行的模板引擎和变量，拿一部合成的电影、一集合成的电视剧各渲染一遍。只渲染走得到的分支，所以另外逐段扫一遍
//! 模板源码，找出藏在条件里的不支持写法。

use std::collections::BTreeSet;
use std::sync::LazyLock;

use jiff::Timestamp;
use jiff::tz::TimeZone;
use mp_config::{RenameKind, Settings};
use mp_message::template::{RenderContext, RenderEnv, Template, render_template, template_for};
use mp_meta::{MediaType, MetaInfo, ParseOptions, parse_metainfo};
use mp_naming::category::CategoryResolver;
use mp_naming::{NamingContext, jinja, naming_dict};
use mp_recognize::MediaInfo;
use regex::Regex;
use serde_json::{Map, Value, json};

use crate::reader::{Reader, describe, system_configs};
use crate::redact::Redactor;
use crate::report::{Finding, Item, Level};

pub const ITEM: (&str, &str) = ("templates", "命名与通知模板");

/// 模板类型的中文名称。
const NOTICES: [(&str, &str); 4] = [
    ("organizeSuccess", "入库成功"),
    ("downloadAdded", "开始下载"),
    ("subscribeAdded", "添加订阅"),
    ("subscribeComplete", "订阅完成"),
];

const INSTANCE: &str = "moviepilot";

/// 合成样例的元数据与媒体信息；`full` 为假时只留最少的字段。
fn sample(kind: RenameKind, full: bool) -> (MetaInfo, MediaInfo) {
    let (title, media_type, fields) = match (kind, full) {
        (RenameKind::Movie, true) => (
            "Sample.Movie.2020.Part1.2160p.WEB-DL.HDR.H265.DDP5.1-CHD.mkv",
            MediaType::Movie,
            json!({"title": "样例电影", "en_title": "Sample Movie", "original_title": "Sample Movie",
                   "year": "2020", "tmdb_id": 1, "imdb_id": "tt0000001", "vote_average": 8.0,
                   "category": "外语电影"}),
        ),
        (RenameKind::Movie, false) => {
            ("Sample.mkv", MediaType::Movie, json!({"title": "样例电影"}))
        }
        (RenameKind::Tv, true) => (
            "Sample.Show.S01E02.2020.2160p.WEB-DL.HDR.H265.DDP5.1-CHD.mkv",
            MediaType::Tv,
            json!({"title": "样例剧集", "en_title": "Sample Show", "original_title": "Sample Show",
                   "year": "2020", "season": 1, "tmdb_id": 2, "imdb_id": "tt0000002",
                   "vote_average": 8.0, "category": "欧美剧"}),
        ),
        (RenameKind::Tv, false) => (
            "Sample.S01E02.mkv",
            MediaType::Tv,
            json!({"title": "样例剧集", "season": 1}),
        ),
    };
    let mut media = MediaInfo::new();
    media.set_type(Some(media_type));
    if let Value::Object(fields) = fields {
        for (key, value) in fields {
            media.set(&key, value);
        }
    }
    let meta = parse_metainfo(title, None, None, &ParseOptions::default());
    (meta, media)
}

fn naming_context(kind: RenameKind, full: bool) -> NamingContext {
    let (meta, media) = sample(kind, full);
    let resolver = CategoryResolver::new(None);
    naming_dict(&meta, &media, Some(".mkv"), None, &resolver, INSTANCE)
        .unwrap_or_else(|_| NamingContext::from_values(Map::new()))
}

/// 模板里 `{{ }}` 与 `{% %}` 中的代码；注释与 `raw` 段不算。
fn code_blocks(template: &str) -> Vec<&str> {
    static BLOCK: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?s)\{%[-+]?\s*raw\s*[-+]?%\}.*?\{%[-+]?\s*endraw\s*[-+]?%\}|\{#.*?#\}|\{\{(.*?)\}\}|\{%(.*?)%\}",
        )
        .expect("固定正则")
    });
    BLOCK
        .captures_iter(template)
        .filter_map(|found| found.get(1).or_else(|| found.get(2)))
        .map(|code| code.as_str())
        .collect()
}

/// 把代码里的字符串内容换成空的 `''`，避免把文字当成代码。
fn without_strings(code: &str) -> String {
    let mut out = String::with_capacity(code.len());
    let mut chars = code.chars();
    while let Some(c) = chars.next() {
        out.push(if c == '"' { '\'' } else { c });
        if matches!(c, '\'' | '"') {
            while let Some(inner) = chars.next() {
                if inner == '\\' {
                    chars.next();
                } else if inner == c {
                    break;
                }
            }
            out.push('\'');
        }
    }
    out
}

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("固定正则")
}

fn finding(level: Level, text: impl Into<String>, advice: &str) -> Finding {
    Finding {
        level,
        text: text.into(),
        advice: Some(advice.to_owned()),
    }
}

/// 过滤器在模板引擎里是否存在；用引擎自己的报错判断。
fn filter_exists(name: &str) -> bool {
    let probe = format!("{{{{ 'x' | {name} }}}}");
    !matches!(jinja::render(&probe, jinja::json_value(&json!({}))),
              Err(error) if error.message.starts_with("No filter named"))
}

/// 扫描源码得到的问题。
fn source_findings(template: &str) -> Vec<Finding> {
    static PERCENT: LazyLock<Regex> = LazyLock::new(|| regex(r"''\s*%"));
    static FILTER: LazyLock<Regex> =
        LazyLock::new(|| regex(r"\|\s*([A-Za-z_][A-Za-z0-9_]*)|^[-+]?\s*filter\s+([A-Za-z_]\w*)"));
    static SLICE: LazyLock<Regex> = LazyLock::new(|| regex(r"([A-Za-z_]\w*)\[[^\]]*:[^\]]*\]"));
    let mut found = Vec::new();
    let mut unknown = BTreeSet::new();
    let (mut percent, mut slice) = (false, BTreeSet::new());
    for block in code_blocks(template) {
        let code = without_strings(block);
        percent |= PERCENT.is_match(&code);
        for filter in FILTER.captures_iter(&code) {
            let name = filter.get(1).or_else(|| filter.get(2));
            let name = name.map_or("", |name| name.as_str());
            if !filter_exists(name) {
                unknown.insert(name.to_owned());
            }
        }
        slice.extend(SLICE.captures_iter(&code).map(|c| c[1].to_owned()));
    }
    if percent {
        found.push(finding(
            Level::Action,
            "用了 '…' % 变量 这种拼数字的写法，Rust 版的模板引擎不支持",
            "把 '%02d' % 变量 改成 '%02d' | format(变量)，结果相同；变量是文字时写成 变量 | int",
        ));
    }
    for name in unknown {
        found.push(finding(
            Level::Action,
            format!("用了 Rust 版没有的过滤器 {name}"),
            "换成别的写法，或去掉这个过滤器",
        ));
    }
    // 标题一定有值；其余变量可能不存在，这时 Python 版报错、Rust 版得到空的结果。
    slice.remove("title");
    if !slice.is_empty() {
        let names: Vec<String> = slice.into_iter().collect();
        found.push(finding(
            Level::Review,
            format!(
                "对变量 {} 取了一段。变量没有值时，Python 版会命名失败，Rust 版会得到 []",
                names.join("、")
            ),
            "在外面加上 {% if 变量 %}…{% endif %}；已经加了的不用管",
        ));
    }
    found
}

/// 试渲染得到的问题：`render` 分别渲染字段齐全与字段最少的样例。
fn rendered(render: impl Fn(bool) -> Result<(), String>) -> Option<Finding> {
    if let Err(error) = render(true) {
        return Some(finding(
            Level::Action,
            format!("用样例渲染失败：{error}"),
            "按提示改正模板后重新检查；改不了的可以先换回默认模板",
        ));
    }
    // 变量缺失时 Python 版同样会报错，不是切换带来的变化，只告知。
    render(false).err().map(|error| {
        finding(
            Level::Info,
            format!(
                "字段齐全时正常，缺少年份、分辨率等字段时会命名失败，Python 版多半也是这样：{error}"
            ),
            "想避免的话，给可能没有值的变量加上 {% if 变量 %}…{% endif %}",
        )
    })
}

/// 源码扫描与试渲染的结果合在一起；扫描已经指出不能用时，不再重复渲染的报错。
fn merge(mut found: Vec<Finding>, rendered: Option<Finding>) -> Vec<Finding> {
    let explained = found.iter().any(|finding| finding.level == Level::Action);
    if let Some(problem) = rendered
        && !(explained && problem.level == Level::Action)
    {
        found.push(problem);
    }
    found.sort_by_key(|finding| finding.level);
    found
}

/// 检查一条命名模板；没有问题时为空。
#[must_use]
pub fn check_naming_template(template: &str, kind: RenameKind) -> Vec<Finding> {
    let result = rendered(|full| {
        jinja::render(template, naming_context(kind, full).template_value())
            .map(|_| ())
            .map_err(|error| error.to_string())
    });
    merge(source_findings(template), result)
}

fn notice_context(kind: RenameKind, full: bool) -> RenderContext {
    let (meta, media) = sample(kind, full);
    let object = |value: Value| value.as_object().cloned();
    RenderContext {
        meta: Some(meta),
        media: Some(media),
        torrent: full
            .then(|| {
                object(
                    json!({"title": "Sample", "site_name": "样例站点", "size": 1_073_741_824,
                    "seeders": 5, "volume_factor": "免费", "pubdate": "2020-01-01 00:00:00",
                    "freedate_diff": "1天", "hit_and_run": false, "labels": ["中字"],
                    "description": "说明"}),
                )
            })
            .flatten(),
        transfer: object(json!({"transfer_type": "link", "file_count": 1,
                                "total_size": 1_073_741_824, "message": null})),
        episodes: None,
        extra: object(
            json!({"season_episode": "S01E02", "download_episodes": "E02",
                             "username": "用户"}),
        )
        .unwrap_or_default(),
    }
}

/// 检查一条按旧写法（字典字面量）保存的通知模板；没有问题时为空。
#[must_use]
pub fn check_notice_template(template: &str) -> Vec<Finding> {
    check_notice(&Template::parse(template))
}

fn check_notice(template: &Result<Template, String>) -> Vec<Finding> {
    let template = match template {
        Ok(template) => template,
        Err(reason) => {
            return vec![finding(
                Level::Action,
                format!("不是有效的模板：{reason}。这一类通知会退回到没有模板的样子"),
                "写成 {'title': '…', 'text': '…'} 的样子，引号和花括号要配对，里面只能是文字",
            )];
        }
    };
    let env = RenderEnv {
        now: Timestamp::UNIX_EPOCH,
        tz: TimeZone::UTC,
        hostname: INSTANCE.to_owned(),
    };
    let mut found: Vec<Finding> = Vec::new();
    for text in template.fields().values().filter_map(Value::as_str) {
        for problem in source_findings(text) {
            if !found.contains(&problem) {
                found.push(problem);
            }
        }
    }
    let result = rendered(|full| {
        for kind in [RenameKind::Movie, RenameKind::Tv] {
            render_template(template, &notice_context(kind, full), &env)?;
        }
        Ok(())
    });
    merge(found, result)
}

fn record(item: &mut Item, label: &str, findings: Vec<Finding>) {
    for found in findings {
        item.push(
            found.level,
            format!("{label}：{}", found.text),
            found.advice.unwrap_or_default(),
        );
    }
}

fn text_field(value: &Value, name: &str) -> bool {
    value[name]
        .as_str()
        .is_some_and(|text| !text.trim().is_empty())
}

fn notices(item: &mut Item, redactor: &Redactor, templates: &Value) -> usize {
    let mut checked = 0;
    for ctype in templates.as_object().into_iter().flat_map(Map::keys) {
        // 省略的字段用默认模板，不必检查；官方版没改过的类型是空对象。
        if templates[ctype].as_object().is_some_and(Map::is_empty) {
            continue;
        }
        let template = match template_for(templates, ctype) {
            Ok(None) => continue,
            Ok(Some(template)) => Ok(template),
            Err(reason) => Err(reason),
        };
        checked += 1;
        let name = NOTICES.iter().find(|(key, _)| key == ctype).map_or_else(
            || redactor.snippet(ctype),
            |(_, name)| format!("「{name}」"),
        );
        record(item, &format!("通知模板{name}"), check_notice(&template));
        if text_field(&templates[ctype], "rich_message") {
            item.review(
                format!("通知模板{name}设置了 Telegram 富文本，Rust 版不支持，改发标题和正文"),
                "看一下标题和正文是否够用",
            );
        }
    }
    checked
}

pub async fn check(reader: &mut Reader, settings: &Settings, redactor: &Redactor) -> Item {
    let mut item = Item::new(ITEM.0, ITEM.1);
    for (kind, name) in [
        (RenameKind::Movie, "电影命名模板"),
        (RenameKind::Tv, "电视剧命名模板"),
    ] {
        let found = check_naming_template(&settings.rename_format(kind), kind);
        record(&mut item, name, found);
    }
    let templates = match reader.begin().await {
        Err(reason) => Err(reason),
        Ok(mut tx) => {
            let saved = system_configs(&mut tx, &["NotificationTemplates"]).await;
            let _ = tx.rollback().await;
            saved.map_err(|error| describe(&error))
        }
    };
    match templates {
        Ok(configs) => {
            configs.report_broken(&mut item);
            let templates = configs.get("NotificationTemplates");
            if !templates.is_null() && !templates.is_object() {
                item.action(
                    "通知模板保存的格式不对，Rust 版会当作没有设置",
                    "在 Python 版的通知设置页面重新保存一次",
                );
            }
            let checked = notices(&mut item, redactor, templates);
            item.summary = format!("试渲染了电影、电视剧命名模板和 {checked} 条通知模板");
        }
        Err(reason) => {
            item.summary = "试渲染了电影、电视剧命名模板".into();
            item.unknown(format!("没能读到通知模板：{reason}"), "");
        }
    }
    item
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_is_separated_from_text() {
        let template =
            "100% {{ a }}{# {{ b }} #}{% raw %}{{ c }}{% endraw %}{% if d %}x{% endif %}";
        assert_eq!(code_blocks(template), [" a ", " if d ", " endif "]);
        assert_eq!(without_strings(r#"'a%' % "b\"c" | x"#), "'' % '' | x");
        // 文字里的百分号、竖线和波浪号不算代码。
        assert!(source_findings("100% {{ ' | nothing % ~ none ' }}").is_empty());
    }

    #[test]
    fn samples_have_the_expected_fields() {
        for kind in [RenameKind::Movie, RenameKind::Tv] {
            let full = naming_context(kind, true).values;
            for name in ["title", "year", "videoFormat", "fileExt", "releaseGroup"] {
                assert!(full.contains_key(name), "缺少 {name}");
            }
            let bare = naming_context(kind, false).values;
            assert!(bare.contains_key("title") && !bare.contains_key("videoFormat"));
        }
        assert_eq!(naming_context(RenameKind::Tv, true).values["season"], "1");
    }
}
