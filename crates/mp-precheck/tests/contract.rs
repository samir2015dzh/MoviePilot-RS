//! 用 Python 真实代码的结果核对检查工具的判断（`contracts/precheck/rules.json`）。
//!
//! 每个例子各在两边运行一遍，再看检查工具怎么说：
//!
//! - 两边结果不同：检查工具必须指出来；Rust 版编译或渲染不了的，必须是「需处理」；
//! - 两边结果相同：不该有「需处理」，提示只允许出现在 [`CAUTIOUS`] 列出的例子上；
//! - 只有 Python 版报错：逐条列在 [`ONLY_RUST`]，切换后会从不能用变成能用，不拦切换。

use std::collections::BTreeSet;

use mp_config::RenameKind;
use mp_message::template::{RenderContext, RenderEnv, Template, render_template};
use mp_meta::{MediaType, MetaInfo, ParseOptions, PreparedWords, parse_metainfo};
use mp_naming::category::CategoryResolver;
use mp_naming::{jinja, naming_dict};
use mp_precheck::{
    Finding, Level, check_custom_word, check_naming_template, check_notice_template,
    check_rule_pattern,
};
use mp_recognize::MediaInfo;
use serde_json::{Map, Value, json};

/// 样例标题或样例影片没有走到不同之处，但确实有差异的例子：工具只看写法，不推断会不会走到。
const CAUTIOUS: [&str; 2] = ["filters/class_tilde", "naming/slice_guarded"];

/// 单独用 Python 的正则模块会报错、Rust 版能用，工具不提示的例子。
///
/// 过滤规则这一组在 Python 版默认开着的 Rust 加速组件里本来就能用，关掉加速才报错，所以多数人切换前后没有变化。
const ONLY_RUST: [&str; 15] = [
    "filters/any_newline",
    "filters/bell_escape",
    "filters/dotnet_named_group",
    "filters/duplicate_names",
    "filters/forward_reference",
    "filters/inner_flag",
    "filters/keep_out",
    "filters/not_property",
    "filters/recursion",
    "filters/unicode_property",
    "filters/unicode_property_is",
    "filters/unicode_property_script",
    "filters/variable_lookbehind",
    "filters/variable_lookbehind_alt",
    "words/pattern_bell_escape",
];

/// 样例影片没有走到那个分支，走到就会失败的例子：要求处理是对的。
const HIDDEN: [&str; 2] = [
    "naming/percent_operator_hidden",
    "naming/unknown_filter_hidden",
];

fn contract() -> Value {
    serde_json::from_str(include_str!("../../../contracts/precheck/rules.json")).unwrap()
}

fn cases<'a>(contract: &'a Value, key: &str) -> Vec<&'a Value> {
    let cases: Vec<&Value> = contract[key].as_array().unwrap().iter().collect();
    assert!(!cases.is_empty());
    cases
}

fn titles(contract: &Value) -> Vec<&str> {
    let titles = contract["titles"].as_array().unwrap();
    titles.iter().map(|title| title.as_str().unwrap()).collect()
}

/// 一个例子两边的情况。
struct Outcome {
    /// Python 版能用。
    python: bool,
    /// Rust 版能用。
    rust: bool,
    /// 两边结果相同。
    same: bool,
}

/// 收集不符合约定的例子，最后一次报出全部。
#[derive(Default)]
struct Judge {
    wrong: Vec<String>,
    cautious: BTreeSet<String>,
    only_rust: BTreeSet<String>,
}

impl Judge {
    fn judge(&mut self, group: &str, case: &Value, outcome: &Outcome, findings: &[Finding]) {
        let name = format!("{group}/{}", case["name"].as_str().unwrap());
        let level = findings.iter().map(|finding| finding.level).min();
        let level = level.filter(|level| *level != Level::Info);
        let problem = match (outcome.python, outcome.rust) {
            (_, false) => (level != Some(Level::Action)).then_some("Rust 版不能用，却没有要求处理"),
            (false, true) => {
                if level.is_none() {
                    self.only_rust.insert(name.clone());
                }
                None
            }
            (true, true) if !outcome.same => level.is_none().then_some("结果不同，却没有提示"),
            (true, true) => {
                if level == Some(Level::Review) {
                    self.cautious.insert(name.clone());
                }
                let expected = HIDDEN.contains(&name.as_str());
                (expected != (level == Some(Level::Action))).then_some("结果相同，不该要求处理")
            }
        };
        if let Some(problem) = problem {
            self.wrong.push(format!("{name}：{problem}；{findings:?}"));
        }
    }

    fn finish(self, group: &str) {
        assert!(self.wrong.is_empty(), "\n{}", self.wrong.join("\n"));
        let listed = |names: &[&str]| -> BTreeSet<String> {
            let prefix = format!("{group}/");
            let names = names.iter().filter(|name| name.starts_with(&prefix));
            names.map(|name| (*name).to_owned()).collect()
        };
        assert_eq!(self.cautious, listed(&CAUTIOUS), "多提示的例子");
        assert_eq!(self.only_rust, listed(&ONLY_RUST), "只有 Rust 能用的例子");
    }
}

#[test]
fn custom_words() {
    let contract = contract();
    let mut judge = Judge::default();
    for case in cases(&contract, "words") {
        let word = case["word"].as_str().unwrap();
        if case["ignored"] == json!(true) {
            assert!(
                matches!(mp_meta::custom_word_parts(word), Ok(None)),
                "{word}"
            );
            assert!(check_custom_word(word).is_empty(), "{word}");
            continue;
        }
        let prepared = PreparedWords::new(&[word.to_owned()]);
        let rust: Vec<Value> = titles(&contract)
            .iter()
            .map(|title| json!(prepared.apply(title, None).title))
            .collect();
        let findings = check_custom_word(word);
        let python = case["errored"] == json!(false);
        let same = case["results"] == json!(rust);
        // 识别词编译不了时两边都只是跳过这一条，所以按检查工具用的同一份分段判断能不能用。
        let usable = match mp_meta::custom_word_parts(word) {
            Ok(None) => true,
            Err(_) => false,
            Ok(Some(parts)) => {
                parts
                    .patterns
                    .iter()
                    .all(|(_, pattern)| mp_meta::regex::Regex::new(pattern).is_ok())
                    && parts.offset.is_none_or(|offset| {
                        mp_meta::calculate_episode_offset(&offset, 1).is_some()
                    })
            }
        };
        let outcome = Outcome {
            python,
            rust: usable,
            same,
        };
        judge.judge("words", case, &outcome, &findings);
        // 两边都不能用时，这条识别词都不起作用。
        if !python && !usable {
            assert!(same, "{word}");
        }
    }
    judge.finish("words");
}

#[test]
fn filter_patterns() {
    let contract = contract();
    let mut judge = Judge::default();
    for case in cases(&contract, "filters") {
        let pattern = case["pattern"].as_str().unwrap();
        let compiled = mp_filter::compile_rule_pattern(pattern);
        let rust = compiled.as_ref().ok().map(|regex| {
            let matched = |title: &&str| json!(regex.is_match(title).unwrap_or(false));
            titles(&contract).iter().map(matched).collect::<Vec<_>>()
        });
        let outcome = Outcome {
            python: case["errored"] == json!(false),
            rust: rust.is_some(),
            same: rust.is_some_and(|rust| case["results"] == json!(rust)),
        };
        judge.judge("filters", case, &outcome, &check_rule_pattern(pattern));
    }
    judge.finish("filters");
}

fn sample(contract: &Value, kind: &str) -> (MetaInfo, MediaInfo) {
    let sample = &contract["media"][kind];
    let title = sample["meta"]["title"].as_str().unwrap();
    let meta = parse_metainfo(title, None, None, &ParseOptions::default());
    let mut media = MediaInfo::new();
    for (key, value) in sample["media"].as_object().unwrap() {
        if key == "type" {
            media.set_type(MediaType::from_zh(value.as_str().unwrap()));
        } else {
            media.set(key, value.clone());
        }
    }
    (meta, media)
}

/// 电影与电视剧的结果合起来判断：任何一个不同都算不同。
fn outcome(case: &Value, render: impl Fn(&str) -> Result<Value, String>) -> Outcome {
    let mut outcome = Outcome {
        python: true,
        rust: true,
        same: true,
    };
    for kind in ["movie", "tv"] {
        let python = &case["results"][kind];
        let rust = render(kind);
        let failed = python.get("error").is_some();
        outcome.python &= !failed;
        outcome.same &= if failed {
            rust.is_err()
        } else {
            rust.as_ref() == Ok(python)
        };
        outcome.rust &= rust.is_ok() || failed;
    }
    outcome
}

#[test]
fn naming_templates() {
    let contract = contract();
    let mut judge = Judge::default();
    let resolver = CategoryResolver::new(None);
    for case in cases(&contract, "naming") {
        let template = case["template"].as_str().unwrap();
        let outcome = outcome(case, |kind| {
            let (meta, media) = sample(&contract, kind);
            let values = naming_dict(&meta, &media, Some(".mkv"), None, &resolver, "moviepilot")
                .map_err(|_| "命名变量".to_owned())?;
            jinja::render(template, values.template_value())
                .map(Value::String)
                .map_err(|error| error.to_string())
        });
        let mut findings = check_naming_template(template, RenameKind::Movie);
        findings.extend(check_naming_template(template, RenameKind::Tv));
        judge.judge("naming", case, &outcome, &findings);
    }
    judge.finish("naming");
}

#[test]
fn notice_templates() {
    let contract = contract();
    let mut judge = Judge::default();
    let env = RenderEnv {
        now: jiff::Timestamp::UNIX_EPOCH,
        tz: jiff::tz::TimeZone::UTC,
        hostname: "moviepilot".to_owned(),
    };
    for case in cases(&contract, "notices") {
        let template = case["template"].as_str().unwrap();
        let outcome = outcome(case, |kind| {
            let (meta, media) = sample(&contract, kind);
            let context = RenderContext {
                meta: Some(meta),
                media: Some(media),
                torrent: None,
                transfer: None,
                episodes: None,
                extra: Map::new(),
            };
            Template::parse(template)
                .and_then(|template| render_template(&template, &context, &env))
                .map(Value::Object)
        });
        judge.judge("notices", case, &outcome, &check_notice_template(template));
    }
    judge.finish("notices");
}
