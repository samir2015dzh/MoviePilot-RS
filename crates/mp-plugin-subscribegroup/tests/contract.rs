//! 与 Python 真实插件对拍：`contracts/subscribe_group/`（`scripts/export_subscribe_group_contract.py` 导出）。
//!
//! 每个场景用同样的数据跑一遍，每一步事件之后比较订阅字段、历史、已处理标记与识别调用。与 Python 有意不同的只有
//! [`DIFFERENCES`] 列出的字段，理由见 crate 说明；列出的必须真的不同，否则失败。需要环境变量 `MOVIEPILOT_TEST_PG_URL`。

mod support;

use std::path::PathBuf;

use mp_plugin_subscribegroup::config::{Config, Rule};
use mp_plugin_subscribegroup::{MANIFEST, form, history, pattern};
use mp_runtime::event::EventType;
use serde_json::{Map, Value, json};
use support::{Harness, Setup};

fn load(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/subscribe_group")
        .join(name);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|cause| panic!("读取 {} 失败：{cause}", path.display()));
    serde_json::from_str(&text).expect("契约 JSON")
}

fn list(value: &Value) -> Vec<Value> {
    value.as_array().cloned().unwrap_or_default()
}

/// 有意不同的字段：场景、字段、订阅里应有的值、是否由插件写入（写进历史）。都是第一步、编号 1 的订阅。
const DIFFERENCES: &[(&str, &str, &str, bool)] = &[
    // 自己填的不覆盖。
    ("添加：自己填的字段", "include", r#""我的""#, false),
    ("添加：自己填的字段", "exclude", r#""不要""#, false),
    ("添加：自己填的字段", "sites", "[2]", false),
    ("添加：自己填的字段", "filter_groups", r#"["组一"]"#, false),
    ("添加：自己填的字段", "resolution", r#""720p""#, false),
    ("添加：自己填的字段", "quality", r#""HDTV""#, false),
    ("添加：自己填的字段", "effect", r#""SDR""#, false),
    ("添加：自己填的字段", "save_path", r#""/我的""#, false),
    // 没有年份时只写名称。
    (
        "添加：路径里的名称没有年份",
        "save_path",
        r#""/媒体/合成剧1""#,
        true,
    ),
    // 写成能匹配这个种子的规则。
    ("下载：特效次序与标题相反", "effect", r#""DV.+HDR""#, true),
    ("下载：联合制作组", "include", r#""ANi.+LoliHouse""#, true),
    ("下载：制作组有特殊字符", "include", r#""A\\+B""#, true),
    ("下载：占位符不在标题里", "include", r#""ADWeb""#, true),
];

/// 从 Python 的结果得到 Rust 应有的订阅与历史。
fn expected(scenario: &str, step: &Value) -> (Value, Vec<Value>) {
    let mut rows = step["subscribes"].clone();
    let mut records = list(&step["history"]);
    for (_, field, value, written) in DIFFERENCES.iter().filter(|(name, ..)| *name == scenario) {
        let value: Value = serde_json::from_str(value).expect("差异的值");
        assert_ne!(rows[0][*field], value, "{scenario} 的 {field} 已经没有差异");
        rows[0][*field] = value.clone();
        let text = records[0]["content"].as_str().expect("内容");
        let mut content: Map<String, Value> = serde_json::from_str(text).expect("内容");
        if *written {
            content.insert((*field).to_owned(), value);
        } else {
            content.shift_remove(*field);
        }
        records[0]["content"] = json!(mp_core::pyjson::dumps_default(&Value::Object(content)));
    }
    // 没有写入任何字段时不记历史。
    records.retain(|record| record["content"] != "{}");
    (rows, records)
}

fn normalize(records: &Value) -> Vec<Value> {
    let mut records = list(records);
    for record in &mut records {
        let time = record["time"].as_str().expect("时间");
        let shape: String = time
            .chars()
            .map(|c| if c.is_ascii_digit() { '0' } else { c })
            .collect();
        assert_eq!(shape, "0000-00-00 00:00:00");
        record["time"] = json!("TIME");
    }
    records
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn events_match_python() {
    let document = load("scenarios.json");
    for (index, scenario) in list(&document["scenarios"]).iter().enumerate() {
        let name = scenario["name"].as_str().expect("场景名");
        let harness = Harness::new(Setup {
            label: &format!("sgc{index}"),
            sites: &document["sites"],
            groups: &document["groups"],
            scenario,
        })
        .await;
        for (at, step) in list(&scenario["steps"]).iter().enumerate() {
            let event = match step["event"].as_str() {
                Some("SubscribeAdded") => EventType::SubscribeAdded,
                _ => EventType::DownloadAdded,
            };
            let sent = harness.send(event, &step["data"]).await;
            sent.unwrap_or_else(|cause| panic!("{name} 第 {at} 步：{cause}"));
            let (rows, records) = expected(name, step);
            assert_eq!(harness.subscribes().await, rows, "{name} 第 {at} 步的订阅");
            let saved = normalize(&harness.data("history").await);
            assert_eq!(saved, records, "{name} 第 {at} 步的历史");
            let handled = harness.data("history_handle").await;
            assert_eq!(handled, step["history_handle"], "{name} 第 {at} 步的标记");
            let calls = std::mem::take(&mut *harness.categories.calls.lock().expect("锁"));
            assert_eq!(json!(calls), step["recognized"], "{name} 第 {at} 步的识别");
        }
        harness.finish().await;
    }
    for (name, ..) in DIFFERENCES {
        let known = list(&document["scenarios"]);
        assert!(known.iter().any(|item| item["name"] == *name), "{name}");
    }
}

/// Python 解析出的规则，换成这里的形式：站点在用到时才查，留的是名称。
fn rule(python: &Value, sites: &Value) -> Rule {
    let fields = [
        ("include", "include"),
        ("exclude", "exclude"),
        ("resolution", "resolution"),
        ("quality", "quality"),
        ("effect", "effect"),
        ("savepath", "save_path"),
    ];
    let text = |value: &Value| value.as_str().map(str::to_owned);
    let names = |id: &Value| {
        let mut sites = sites.as_array().into_iter().flatten();
        text(&sites.find(|site| site["id"] == *id).expect("站点")["name"])
    };
    Rule {
        texts: fields
            .into_iter()
            .filter_map(|(key, field)| Some((field, text(&python[key])?)))
            .collect(),
        sites: list(&python["sites"]).iter().filter_map(names).collect(),
        filter_groups: list(&python["filter_groups"])
            .iter()
            .filter_map(text)
            .collect(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn configs_match_python() {
    let document = load("config.json");
    let sites = load("scenarios.json")["sites"].clone();
    let active: Vec<String> = list(&sites)
        .iter()
        .filter(|site| site["is_active"] == true)
        .filter_map(|site| site["name"].as_str().map(str::to_lowercase))
        .collect();
    let scenario = json!({"data": {}});
    let harness = Harness::new(Setup {
        label: "sgcfg",
        sites: &sites,
        groups: &json!([]),
        scenario: &scenario,
    })
    .await;
    for item in list(&document["configs"]) {
        let name = item["name"].as_str().expect("名称");
        let given = item["config"].as_object().expect("配置");
        let mut config = Config::parse(given);
        for rule in config.rules.values_mut() {
            rule.sites
                .retain(|site| active.contains(&site.to_lowercase()));
            for site in &mut rule.sites {
                *site = if site == "红叶pt" {
                    "红叶PT".into()
                } else {
                    site.clone()
                };
            }
        }
        let python = item["rules"].as_object().expect("规则");
        assert_eq!(config.rules.len(), python.len(), "{name}");
        for (category, wanted) in python {
            assert_eq!(config.rules[category], rule(wanted, &sites), "{name}");
        }
        for (key, value) in [
            ("history", json!([])),
            ("history_handle", json!(["电视剧:tmdb:1"])),
        ] {
            let saved = harness.runtime.store().save_data(support::ID, key, &value);
            saved.await.expect("数据");
        }
        harness.configure(&item["config"]).await;
        assert_eq!(
            Value::Object(harness.config().await),
            item["saved"],
            "{name}"
        );
        let state = config.enabled || config.category;
        assert_eq!(json!(state), item["state"], "{name}");
        let data = harness.runtime.store().all_data(support::ID).await;
        let mut kept: Vec<String> = data.expect("数据").into_keys().collect();
        kept.sort();
        assert_eq!(json!(kept), item["kept"], "{name}");
    }
    harness.finish().await;
}

#[test]
fn texts_match_python() {
    for item in list(&load("config.json")["texts"]) {
        let (field, text) = (item["field"].as_str(), item["text"].as_str());
        let result = pattern::standard(field.expect("字段"), text.expect("文字"));
        assert_eq!(item["result"], result, "{text:?}");
    }
}

#[test]
fn page_matches_python() {
    for item in list(&load("config.json")["pages"]) {
        let saved = Some(item["history"].clone()).filter(|value| !value.is_null());
        assert_eq!(
            json!(history::page(saved)),
            item["page"],
            "{}",
            item["name"]
        );
    }
}

#[test]
fn form_and_manifest_match_python() {
    let document = load("config.json");
    let mut python = document["form"].clone();
    // 二级分类填充不再覆盖自己填的，说明随之改了。
    let path = "/conf/0/content/5/content/0/content/0/props/text";
    let text = python.pointer_mut(path).expect("说明");
    let old = "会强制覆盖！";
    assert!(text.as_str().is_some_and(|text| text.contains(old)));
    let new = "会替换来自默认订阅设置的值，不会覆盖添加订阅时自己填写的属性！";
    *text = json!(text.as_str().unwrap_or_default().replace(old, new));
    let form = form();
    assert_eq!(json!({"conf": form.conf, "model": form.model}), python);

    let attributes = &document["attributes"];
    let ours = json!({
        "plugin_name": MANIFEST.name,
        "plugin_desc": MANIFEST.desc,
        "plugin_icon": MANIFEST.icon,
        "plugin_version": MANIFEST.version,
        "plugin_author": MANIFEST.author,
        "author_url": MANIFEST.author_url,
        "plugin_order": MANIFEST.order,
        "auth_level": MANIFEST.auth_level,
    });
    assert_eq!(&ours, attributes);
}
