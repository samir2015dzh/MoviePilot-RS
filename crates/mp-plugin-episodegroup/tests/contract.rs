//! 与 Python 真实插件对拍：`contracts/episode_group/`（`scripts/export_episode_group_contract.py` 导出）。
//!
//! 每个场景用同样的材料跑一遍，每一步之后比较条目、分集图、媒体目录、下载、数据、通知、系统消息与接口应答。
//! 对所有场景都成立的差别由 [`Expected::new`] 换算，个别场景的由 [`DIFFERENCES`] 列出，理由见 crate 说明；
//! 列出的必须真的不同，否则失败。需要环境变量 `MOVIEPILOT_TEST_PG_URL`。

mod support;

use std::collections::BTreeMap;
use std::path::PathBuf;

use mp_downloader::pyfmt::truthy;
use mp_plugin_episodegroup::{Config, ImageMode, MANIFEST, form, page};
use serde_json::{Map, Value, json};
use support::{Harness, Options, list, lock, reply};

fn load(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/episode_group")
        .join(name);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|cause| panic!("读取 {} 失败：{cause}", path.display()));
    serde_json::from_str(&text).expect("契约 JSON")
}

/// 一步之后的样子，两边都换算成这个再比。
#[derive(Debug, Clone, PartialEq)]
struct Outcome {
    /// 分集条目；主图标签换成上传过的图片名称。
    items: Map<String, Value>,
    files: Value,
    downloads: Vec<String>,
    messages: Value,
    alerts: Value,
    reply: Value,
    data: Value,
    /// 对 Emby 的请求，按次序；列出差异的一步不比，由条目与下载看出来。
    requests: Option<Vec<String>>,
}

fn sequence(requests: &[Value]) -> Vec<String> {
    let names = requests
        .iter()
        .map(|entry| entry["request"].as_str().expect("请求"));
    names.map(str::to_owned).collect()
}

/// 条目现在的主图是哪一张：编号 → 上传过的图片。
type Pictures = BTreeMap<String, String>;

fn upload(entry: &Value) -> Option<(String, String)> {
    let request = entry["request"]
        .as_str()?
        .strip_prefix("POST /emby/Items/")?;
    let id = request.strip_suffix("/Images/Primary")?;
    Some((id.to_owned(), entry["body"].as_str()?.to_owned()))
}

/// 记下成功的上传；失败的由条目的标签看出来。
fn normalize(items: &[Value], requests: &[Value], pictures: &mut Pictures) -> Map<String, Value> {
    let sent: Pictures = requests.iter().filter_map(upload).collect();
    let mut found = Map::new();
    for item in items.iter().filter(|item| item["Type"] == "Episode") {
        let id = item["Id"].as_str().expect("编号").to_owned();
        let mut item = item.clone();
        let tag = item["ImageTags"]["Primary"].as_str().unwrap_or_default();
        if tag.starts_with("uploaded-") {
            if let Some(name) = sent.get(&id) {
                pictures.insert(id.clone(), name.clone());
            }
            item["ImageTags"]["Primary"] = json!(pictures[&id]);
        }
        found.insert(id, item);
    }
    found
}

/// 与 Python 有意不同的一处。
enum Change {
    /// 这些分集不写，保持这一步之前的样子。
    Kept(&'static [&'static str]),
    /// 这个分集写成 TMDB 编号为第二项的那一集。
    Written(&'static str, i64),
    /// 分集条目的一个字段。
    Item(&'static str, &'static str, &'static str),
    /// 主图还是原来的。
    Picture(&'static [&'static str]),
    /// 只下载这些图片。
    Downloads(&'static [i64]),
    /// 没有改写任何内容，所以不通知。
    Silent,
    /// 自动刮削成功的通知。
    Notified,
    /// 接口应答、系统消息与通知按失败的来。
    Failed,
    /// 直接拒绝，什么都没有开始。
    Refused(&'static str),
    /// 媒体目录里没有写入图片。
    NoFiles,
}

use Change::{Downloads, Failed, Item, Kept, NoFiles, Notified, Picture, Refused, Silent, Written};

const ALL: &[&str] = &["s1-1-1", "s1-1-2", "s1-1-3"];
/// 整部剧都不写。
const NOTHING: &[Change] = &[Kept(ALL), Downloads(&[]), Silent];
/// 三集都按次序写入。
const EVERYTHING: &[Change] = &[
    Written("s1-1-1", 11),
    Written("s1-1-2", 12),
    Written("s1-1-3", 13),
    Downloads(&[11, 12, 13]),
    Notified,
];

#[rustfmt::skip]
const DIFFERENCES: &[(&str, usize, &[Change])] = &[
    // 按集号对应，不按次序。
    ("自动：只有后半季", 0, &[Kept(&["s1-1-13", "s1-1-14", "s1-1-15"]), Downloads(&[]), Silent]),
    ("自动：中间缺一集", 0, &[Kept(&["s1-1-1", "s1-1-2", "s1-1-4"]), Downloads(&[]), Silent]),
    ("手动：缺前面的集", 0, &[Written("s1-1-2", 12), Written("s1-1-3", 13), Downloads(&[12, 13])]),
    ("手动：中间缺一集", 0, &[Written("s1-1-3", 13), Downloads(&[11, 13])]),
    ("手动：另有第 0 集特别篇", 0, &[Kept(&["s1-1-0"]), Written("s1-1-1", 11), Written("s1-1-2", 12), Written("s1-1-3", 13)]),
    ("两集在一个文件里", 0, &[Written("s1-1-3", 13), Downloads(&[13]), Notified]),
    // 不能确定用哪一个剧集组。
    ("自动：两个剧集组都对得上", 0, NOTHING),
    ("自动：同一集分在两季", 0, &[Kept(&["s1-1-1", "s1-2-1"]), Downloads(&[]), Silent]),
    ("自动：一个剧集组查询失败", 0, NOTHING),
    // 空的标题、简介不写，也不锁定。
    ("标题与简介是空的", 0, NOTHING),
    ("简介是空的", 0, &[
        Item("s1-1-1", "Overview", r#""旧简介1""#), Item("s1-1-1", "LockData", "false"), Item("s1-1-1", "LockedFields", r#"["Name"]"#),
        Item("s1-1-2", "Overview", r#""旧简介2""#), Item("s1-1-2", "LockData", "false"), Item("s1-1-2", "LockedFields", r#"["Name"]"#),
        Item("s1-1-3", "Overview", r#""旧简介3""#), Item("s1-1-3", "LockData", "false"), Item("s1-1-3", "LockedFields", r#"["Name"]"#),
    ]),
    // 确定是这部剧才写。
    ("找剧：两部同名，都没有编号", 0, &[Kept(&["s2-1-1", "s2-1-2", "s2-1-3"]), Downloads(&[]), Silent]),
    ("找剧：两部同名，前一部编号一致", 0, EVERYTHING),
    ("找剧：编号一致但标题不同", 0, EVERYTHING),
    ("找剧：标题有特殊字符", 0, EVERYTHING),
    ("找剧：条目查询失败", 0, NOTHING),
    ("分集列表没有取全", 0, NOTHING),
    // 元数据没有写进去时不传图，图与内容才是一套。
    ("一集写入失败", 0, &[Picture(&["s1-1-2"]), Downloads(&[11, 13])]),
    ("全部写入失败", 0, &[Picture(ALL), Downloads(&[])]),
    // 内容没有变就不写，同一张图不重传。
    ("重复入库", 1, &[Downloads(&[]), Silent]),
    ("重复入库：所有者换过图", 2, &[Picture(&["s1-1-2"]), Downloads(&[]), Silent]),
    ("锁定的也刮削", 1, &[Downloads(&[]), Silent]),
    ("手动：重复执行", 1, &[Downloads(&[])]),
    // 锁定且已有图的不动。
    ("锁定且有图", 0, &[Picture(ALL), Downloads(&[]), Silent]),
    ("手动：全部锁定", 0, &[Picture(ALL), Downloads(&[]), Failed]),
    ("接口：没有这个剧集组", 0, &[Refused("待处理数据里没有这个剧集组，请刷新页面后再试")]),
    // 映射里不能有上级目录。
    ("目录：映射里有上级目录", 0, &[NoFiles, Downloads(&[])]),
];

/// 结果相同、但少发的查询：对不上的集不查；搜索结果里编号已经不同的不再查详情。
const NOT_ASKED: &[(&str, usize, &str)] = &[
    ("手动：库里多一集", 0, "GET /emby/Users/user-1/Items/s1-1-4"),
    ("找剧：编号不一致", 0, "GET /emby/Users/user-1/Items/s1"),
];

/// 由 Python 的结果得到这里应有的结果。
struct Expected {
    before: Map<String, Value>,
    pictures: Pictures,
}

impl Expected {
    fn step(&mut self, name: &str, at: usize, step: &Value) -> Outcome {
        let mut items = normalize(
            &list(&step["items"]),
            &list(&step["requests"]),
            &mut self.pictures,
        );
        for (id, item) in &mut items {
            // Python 提交时会丢掉不认识的字段，季集号写成文字；这里原样带回，写成数字。
            let fields = item.as_object_mut().expect("条目");
            for key in ["ParentIndexNumber", "IndexNumber"] {
                if let Some(text) = fields[key].as_str() {
                    fields[key] = json!(text.parse::<i64>().expect("季集号"));
                }
            }
            for (key, value) in self.before[id].as_object().expect("条目") {
                // 媒体流两边都不提交，由 Emby 自己维护；替身没有保留它。
                if key != "MediaSources" {
                    fields.entry(key.clone()).or_insert_with(|| value.clone());
                }
            }
        }
        let texts = |value: &Value| {
            list(value)
                .iter()
                .map(|text| text.as_str().expect("文字").to_owned())
                .collect()
        };
        let mut outcome = Outcome {
            items,
            files: step["files"].clone(),
            downloads: texts(&step["downloads"]),
            messages: step["messages"].clone(),
            alerts: step["alerts"].clone(),
            reply: step["reply"].clone(),
            data: step["data"].clone(),
            requests: Some(sequence(&list(&step["requests"]))),
        };
        for (_, _, request) in NOT_ASKED
            .iter()
            .filter(|(scenario, index, _)| *scenario == name && *index == at)
        {
            let requests = outcome.requests.as_mut().expect("请求");
            let known = requests.iter().position(|known| known == request);
            requests.remove(known.expect("Python 发过这个请求"));
        }
        let changes = DIFFERENCES
            .iter()
            .filter(|(scenario, index, _)| *scenario == name && *index == at);
        for change in changes.flat_map(|(_, _, changes)| *changes) {
            let python = Outcome {
                requests: None,
                ..outcome.clone()
            };
            outcome.requests = None;
            self.apply(change, step, &mut outcome);
            assert_ne!(python, outcome, "{name} 第 {at} 步已经没有列出的差异");
        }
        self.before.clone_from(&outcome.items);
        outcome
    }

    fn apply(&self, change: &Change, step: &Value, outcome: &mut Outcome) {
        match change {
            Kept(ids) => {
                for id in *ids {
                    outcome.items[*id] = self.before[*id].clone();
                }
            }
            Item(id, field, value) => {
                outcome.items[*id][*field] = serde_json::from_str(value).expect("差异的值");
            }
            Written(id, number) => {
                let item = &mut outcome.items[*id];
                item["Name"] = json!(format!("新标题{number}"));
                item["Overview"] = json!(format!("新简介{number}"));
                item["CommunityRating"] = json!(8.5);
                item["LockData"] = json!(true);
                item["LockedFields"] = json!(["Name", "Overview"]);
                item["ImageTags"]["Primary"] = json!(format!("a{number}.jpg"));
                item.as_object_mut()
                    .expect("条目")
                    .shift_remove("MediaSources");
            }
            Picture(ids) => {
                for id in *ids {
                    let before = self.before[*id]["ImageTags"].clone();
                    outcome.items[*id]["ImageTags"] = before;
                }
            }
            Downloads(numbers) => {
                let url = |number| format!("https://image.tmdb.org/t/p/original/a{number}.jpg");
                outcome.downloads = numbers.iter().map(url).collect();
            }
            Silent => outcome.messages = json!([]),
            Notified => {
                let title = step["mediainfo"]["title"].as_str().expect("剧名");
                let text = format!("媒体名称：{title}\n发行年份: 2024\n剧集组数: 1");
                let title = "【已自动匹配的剧集组】";
                outcome.messages = json!([{"mtype": "手动处理", "title": title, "text": text}]);
            }
            NoFiles => {
                let files = outcome.files.as_object_mut().expect("文件");
                files.retain(|name, _| name.ends_with("mkv"));
            }
            Failed => {
                outcome.reply = json!({"success": false, "message": "执行失败, 请查看插件日志"});
                outcome.alerts[1]["text"] = json!("执行失败, 请查看插件日志！");
                let message = &mut outcome.messages[0];
                message["title"] = json!("【剧集组处理结果: 失败】");
                let text = format!(
                    "{}\n注意: 失败原因请查看日志..",
                    message["text"].as_str().expect("正文")
                );
                message["text"] = json!(text);
            }
            Refused(reason) => {
                outcome.reply = json!({"success": false, "message": reason});
                (outcome.alerts, outcome.messages) = (json!([]), json!([]));
            }
        }
    }
}

async fn actual(harness: &Harness, step: &Value, pictures: &mut Pictures) -> Outcome {
    let mut answer = Value::Null;
    if step.get("event").is_some() {
        harness.transfer(&step["mediainfo"]).await;
    } else if let Some(id) = step["edit"].as_str() {
        let mut stand = lock(&harness.emby.0);
        let fields = step["fields"].as_object().expect("字段").clone();
        stand.items[id]
            .as_object_mut()
            .expect("条目")
            .extend(fields);
    } else {
        let api = step["api"].as_str().expect("接口");
        let (success, message) = reply(&harness.call(api, &step["query"]).await);
        answer = json!({"success": success, "message": message});
    }
    let mut data = harness.data().await;
    for record in data.as_object_mut().expect("数据").values_mut() {
        // 原插件没有这两项，由 `safety.rs` 验证。
        let record = record.as_object_mut().expect("数据");
        record.shift_remove("image_state");
        record.shift_remove("selected_group");
    }
    let (items, requests) = {
        let mut stand = lock(&harness.emby.0);
        let items: Vec<Value> = stand.items.values().cloned().collect();
        (items, std::mem::take(&mut stand.log))
    };
    let mut messages = harness.messages();
    for message in &mut messages {
        message.as_object_mut().expect("通知").shift_remove("link");
    }
    let alerts = harness.alerts().into_iter();
    let alerts: Vec<Value> = alerts
        .map(|(title, text)| json!({"title": title, "text": text}))
        .collect();
    let downloads = harness.downloads();
    harness.proxy_clear();
    assert_eq!(harness.leftovers(), 0, "临时文件");
    Outcome {
        items: normalize(&items, &requests, pictures),
        files: harness.files().into(),
        downloads,
        messages: messages.into(),
        alerts: alerts.into(),
        reply: answer,
        data,
        requests: Some(sequence(&requests)),
    }
}

/// 两边不同的地方，逐项写出来。
fn compare(place: &str, expected: &Outcome, actual: &Outcome, wrong: &mut Vec<String>) {
    let mut check = |what: &str, expected: &Value, actual: &Value| {
        if expected != actual {
            wrong.push(format!(
                "{place} {what}\n  应有 {expected}\n  实际 {actual}"
            ));
        }
    };
    for (id, item) in &expected.items {
        let found = &actual.items[id];
        for (key, value) in item.as_object().expect("条目") {
            check(&format!("{id}.{key}"), value, &found[key]);
        }
        for key in found.as_object().expect("条目").keys() {
            check(
                &format!("{id}.{key}"),
                &json!(item.get(key).is_some()),
                &json!(true),
            );
        }
    }
    check("文件", &expected.files, &actual.files);
    check("下载", &json!(expected.downloads), &json!(actual.downloads));
    check("通知", &expected.messages, &actual.messages);
    check("系统消息", &expected.alerts, &actual.alerts);
    check("应答", &expected.reply, &actual.reply);
    check("数据", &expected.data, &actual.data);
    if let Some(requests) = &expected.requests {
        check("请求", &json!(requests), &json!(actual.requests));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scenarios_match_python() {
    let document = load("scenarios.json");
    let scenarios = list(&document["scenarios"]);
    let mut wrong = Vec::new();
    for scenario in &scenarios {
        let name = scenario["name"].as_str().expect("场景名");
        let options = Options {
            label: "contract",
            ..Options::default()
        };
        let harness = Harness::new(scenario, options).await;
        let mut expected = Expected {
            before: normalize(&list(&scenario["items"]), &[], &mut Pictures::new()),
            pictures: Pictures::new(),
        };
        let mut pictures = Pictures::new();
        for (at, step) in list(&scenario["steps"]).iter().enumerate() {
            let wanted = expected.step(name, at, step);
            let found = actual(&harness, step, &mut pictures).await;
            compare(&format!("{name} 第 {at} 步"), &wanted, &found, &mut wrong);
        }
        harness.finish().await;
    }
    assert!(
        wrong.is_empty(),
        "{} 处不同\n{}",
        wrong.len(),
        wrong.join("\n")
    );
    for (name, step, _) in DIFFERENCES {
        let known = scenarios.iter().find(|item| item["name"] == *name);
        let known = known.unwrap_or_else(|| panic!("没有场景 {name}"));
        assert!(*step < list(&known["steps"]).len(), "{name}");
    }
}

#[test]
fn configs_match_python() {
    for case in list(&load("config.json")["configs"]) {
        let name = &case["name"];
        let config = Config::from_map(case["config"].as_object().expect("配置"));
        let mode = match config.image_mode {
            ImageMode::Server => "off",
            ImageMode::Auto => "auto",
            ImageMode::LocalOnly => "local_only",
        };
        let values = json!({
            "enabled": config.enabled,
            "notify": config.notify,
            "autorun": config.autorun,
            "ignorelock": config.ignore_lock,
            "delay": config.delay.as_secs(),
            "allowlist": config.allowlist,
            "local_image_mode": mode,
            "local_image_storage": config.storage,
            "local_image_overwrite": config.overwrite,
            "local_image_mappings": config.mappings,
        });
        let mut python = case["values"].clone();
        for key in ["enabled", "notify", "autorun", "ignorelock"] {
            // 原插件留着原值，用到时才看真假。
            python[key] = json!(truthy(&python[key]));
        }
        if name == "没有配置" {
            // 原插件这时不读配置，延迟还是类属性里的 0；反正也没有启用。
            assert_eq!(python["delay"], 0);
            python["delay"] = json!(120);
        }
        if name == "不认识的图片方式" {
            // 原插件留着原值，写图时只认 auto 与 local_only，其余都写媒体服务器。
            python["local_image_mode"] = json!("off");
        }
        assert_eq!(values, python, "{name}");
        assert_eq!(
            json!(config.max_wait.as_secs_f64()),
            case["max_wait"],
            "{name}"
        );
    }
}

/// 说明文字里不再成立的部分改了，其余与原插件逐项相同。
const FORM_DIFFERENCES: &[&str] = &["/0/content/8/content/0/content/0/props/text"];

/// 两个 JSON 不同的地方。
fn differences(place: &str, python: &Value, ours: &Value, found: &mut Vec<String>) {
    match (python, ours) {
        (Value::Object(left), Value::Object(right)) if left.keys().eq(right.keys()) => {
            for (key, value) in left {
                differences(&format!("{place}/{key}"), value, &right[key], found);
            }
        }
        (Value::Array(left), Value::Array(right)) if left.len() == right.len() => {
            for (at, value) in left.iter().enumerate() {
                differences(&format!("{place}/{at}"), value, &right[at], found);
            }
        }
        _ if python != ours => found.push(place.to_owned()),
        _ => {}
    }
}

#[test]
fn form_and_manifest_match_python() {
    let document = load("config.json");
    let ours = form();
    let mut found = Vec::new();
    differences("", &document["form"]["conf"], &json!(ours.conf), &mut found);
    assert_eq!(found, FORM_DIFFERENCES);
    assert_eq!(json!(ours.model), document["form"]["model"]);
    let attributes = json!({
        "plugin_name": MANIFEST.name,
        "plugin_desc": MANIFEST.desc,
        "plugin_icon": MANIFEST.icon,
        "plugin_version": MANIFEST.version,
        "plugin_author": MANIFEST.author,
        "author_url": MANIFEST.author_url,
        "plugin_order": MANIFEST.order,
        "auth_level": MANIFEST.auth_level,
    });
    assert_eq!(attributes, document["attributes"]);
    let mut paths: Vec<&str> = MANIFEST.apis.iter().map(|api| api.path).collect();
    paths.sort_unstable();
    let known: Vec<Value> = list(&document["apis"]);
    assert_eq!(
        json!(paths),
        json!(known.iter().map(|api| &api["path"]).collect::<Vec<_>>())
    );
}

#[test]
fn pages_match_python() {
    for case in list(&load("config.json")["pages"]) {
        let data = case["data"].as_object().expect("数据");
        assert_eq!(json!(page(data.iter())), case["page"], "{}", case["name"]);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn migrations_match_python() {
    for case in list(&load("config.json")["migrations"]) {
        let before = &case["before"];
        let key = before["key"].as_str().expect("键");
        let scenario = json!({"config": {"enabled": false}, "data": {key: before["value"]}});
        let options = Options {
            label: "migrate",
            ..Options::default()
        };
        let harness = Harness::new(&scenario, options).await;
        assert_eq!(harness.data().await, case["after"], "{}", case["name"]);
        harness.finish().await;
    }
}
