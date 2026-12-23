//! 与 Python 真实插件对拍：`contracts/downloader_helper/`（`scripts/export_downloader_helper_contract.py` 导出）。
//!
//! 每个场景用同样的任务、数据文件与配置跑一遍，逐步比较修改任务的请求与通知，最后比较任务、数据文件与插件配置。
//! 有意与 Python 不同的步骤都列在 [`DIFFERENCES`] 里，写明 Rust 应有的请求；列出来却与 Python 相同时也算失败。
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`。

mod support;

use std::path::PathBuf;

use jiff::tz::TimeZone;
use mp_plugin_downloaderhelper::config::{Config, parse_tracker_mappings};
use mp_plugin_downloaderhelper::{MANIFEST, SERVICE, form, service};
use mp_runtime::event::EventType;
use serde_json::{Value, json};
use support::webui::Qb;
use support::{Client, Harness, ID, Setup, TestSites, rooted};

fn load(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/downloader_helper")
        .join(name);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|cause| panic!("读取 {} 失败：{cause}", path.display()));
    serde_json::from_str(&text).expect("契约 JSON")
}

fn list(value: &Value) -> Vec<Value> {
    value.as_array().cloned().unwrap_or_default()
}

fn text(value: &Value) -> String {
    value.as_str().expect("文字").to_owned()
}

/// 有意不同的步骤：场景、第几步、原因、Rust 的请求。请求写成“下载器 动作 任务编号 内容”。
const DIFFERENCES: &[(&str, usize, &str, &[&str])] = &[
    (
        "标签：换掉旧的站点标签",
        0,
        "不带前缀的旧标签可能是用户的，不移除",
        &[
            "一 addTags 1 站点/甲站",
            "一 removeTags 1 站点/alpha",
            "一 addTags 2 站点/映射站",
            "一 removeTags 2 站点/chdbits,站点/ptchdbits",
        ],
    ),
    (
        "标签：没有前缀",
        0,
        "没有前缀时不移除站点标签",
        &["一 addTags 1 甲站", "一 addTags 2 PT,乙站"],
    ),
    (
        "标签：BT 任务改为全选",
        0,
        "Python 在这里出错，整个下载器都不处理",
        &["一 removeTags 1 非全", "一 start 2"],
    ),
    // 内容路径已经不存在：只删任务，不让下载器删数据。
    (
        "源文件：单文件任务",
        0,
        "没有残留时不要求删数据",
        &["一 delete 1 false"],
    ),
    (
        "源文件：在更深的目录里",
        0,
        "没有残留时不要求删数据",
        &["一 delete 1 false"],
    ),
    (
        "源文件：辅种",
        0,
        "没有残留时不要求删数据",
        &[
            "一 delete 1 false",
            "一 delete 3 false",
            "二 delete 4 false",
        ],
    ),
    (
        "源文件：下载中的任务",
        0,
        "没有残留时不要求删数据",
        &["一 delete 7 false", "一 delete 8 false"],
    ),
    (
        "任务删除：辅种",
        0,
        "没有残留时不要求删数据",
        &["一 delete 2 false"],
    ),
    // 修正的误删。
    ("源文件：其他状态", 0, "只删已完成与丢失文件的", &[]),
    (
        "源文件：别处的同名任务",
        0,
        "数据路径不同的不删",
        &["一 delete 1 false"],
    ),
    (
        "源文件：数据目录没有挂载",
        0,
        "保存目录不在就分不清，不删",
        &[],
    ),
    ("任务删除：数据还在", 0, "还有数据文件，不删", &[]),
    ("任务删除：别处的同名任务", 0, "数据路径不同的不删", &[]),
    (
        "任务删除：几个下载器里的快照",
        0,
        "每个快照都看",
        &["一 delete 2 false", "二 delete 3 false"],
    ),
    ("丢失文件：单个任务", 0, "第一次看到时不删", &[]),
    (
        "丢失文件：单个任务",
        2,
        "过一段时间仍然丢失才删",
        &["一 delete 1 false"],
    ),
    ("丢失文件：本机还看得到", 0, "本机还有文件，不删", &[]),
    (
        "丢失文件：一大批",
        0,
        "太多，可能是没有挂载，一个都不删",
        &[],
    ),
    (
        "丢失文件：由别的事件触发",
        0,
        "事件只处理对应的任务",
        &["一 delete 1 false"],
    ),
];

fn describe(write: &Value) -> String {
    let index = u64::from_str_radix(write["hashes"].as_str().expect("哈希"), 16).expect("编号");
    let client = text(&write["client"]).replace("下载器", "");
    let tags: Vec<String> = list(&write["tags"]).iter().map(text).collect();
    let more = write.get("files").map_or(tags.join(","), Value::to_string);
    format!("{client} {} {index} {more}", text(&write["path"]))
        .trim_end()
        .to_owned()
}

/// Python 先移除再添加，Rust 先添加再移除。
fn reordered(mut writes: Vec<String>) -> Vec<String> {
    let task = |write: &str| write.split(' ').nth(2).map(str::to_owned);
    let mut index = 0;
    while index + 1 < writes.len() {
        let (first, second) = (&writes[index], &writes[index + 1]);
        if first.contains(" removeTags ")
            && second.contains(" addTags ")
            && task(first) == task(second)
        {
            writes.swap(index, index + 1);
            index += 1;
        }
        index += 1;
    }
    writes
}

fn clients(specs: &Value) -> Vec<Client> {
    let client = |spec: &Value| Client {
        connected: spec["connected"] != false,
        conf: json!({"enabled": spec["enabled"] != false, "default": spec["default"] == true}),
        qb: Qb {
            torrents: list(&spec["torrents"]),
            transfer: spec.get("transfer").cloned().unwrap_or(json!({})),
            server_state: spec.get("server_state").cloned().unwrap_or(json!({})),
            ..Qb::default()
        },
        ..Client::new(&text(&spec["name"]), Vec::new())
    };
    list(specs).iter().map(client).collect()
}

fn sites(contract: &Value) -> TestSites {
    let site = |site: &Value| {
        (
            text(&site["key"]),
            text(&site["name"]),
            text(&site["domain"]),
        )
    };
    TestSites {
        sites: list(&contract["sites"]).iter().map(site).collect(),
        ..TestSites::default()
    }
}

async fn replay(contract: &Value, index: usize, scenario: &Value, used: &mut usize) {
    let name = text(&scenario["name"]);
    let h = Harness::new(
        &format!("dhelper{index}"),
        Setup {
            clients: clients(&scenario["clients"]),
            sites: sites(contract),
            config: scenario["config"].clone(),
            files: list(&scenario["files"]).iter().map(text).collect(),
            ..Setup::default()
        },
    )
    .await;
    let mut differs = false;
    for (at, step) in list(&scenario["steps"]).iter().enumerate() {
        for path in list(&step["remove"]) {
            h.root.remove(&text(&path));
        }
        let listening = scenario["config"]["listen_source_file_event"] != false;
        match step["kind"].as_str().expect("步骤") {
            "service" => h.round().await,
            "once" => h.once().await,
            "wait" => h.wait(step["minutes"].as_i64().expect("分钟")),
            "added" => h.send(EventType::DownloadAdded, &step["data"]).await,
            kind => {
                let kind = if kind == "source" {
                    EventType::DownloadFileDeleted
                } else {
                    EventType::DownloadDeleted
                };
                if listening && step["data"]["torrents"] != json!([]) {
                    h.deletion(kind, &step["data"]).await;
                } else {
                    h.send(kind, &step["data"]).await;
                }
            }
        }
        let found: Vec<String> = h.writes().iter().map(describe).collect();
        let python = reordered(list(&step["writes"]).iter().map(describe).collect());
        let difference = DIFFERENCES
            .iter()
            .find(|(known, step, ..)| *known == name && *step == at);
        let count = python.len();
        let expected = if let Some((_, _, why, writes)) = difference {
            *used += 1;
            differs = true;
            assert_ne!(
                json!(writes),
                json!(python),
                "{name} 第 {at} 步：与 Python 相同，不该列为“{why}”"
            );
            writes.iter().map(|write| (*write).to_owned()).collect()
        } else {
            python
        };
        assert_eq!(found, expected, "{name} 第 {at} 步");
        let messages = h.messages();
        if difference.is_none() || expected.len() == count {
            let shown = |message: &Value| json!({"title": message["title"], "text": message["text"], "mtype": message["mtype"]});
            let messages: Vec<Value> = messages.iter().map(shown).collect();
            let python = list(&step["messages"]);
            assert_eq!(messages, python, "{name} 第 {at} 步的通知");
        }
    }
    let last = &scenario["final"];
    let config = rooted(&last["config"], h.root.text());
    assert_eq!(Value::Object(h.config().await), config, "{name} 的配置");
    if !differs {
        assert_eq!(json!(h.root.files()), last["files"], "{name} 的数据文件");
        for client in &h.clients {
            let state = client.qb().state();
            assert_eq!(
                state,
                last["clients"][client.name()],
                "{name} {} 的任务",
                client.name()
            );
        }
    }
    h.finish().await;
}

/// 分成几组并行跑；每组返回用到的差异条数。
async fn part(part: usize) {
    let contract = load("scenarios.json");
    let scenarios = list(&contract["scenarios"]);
    let mut used = 0;
    let mine = |name: &str| {
        scenarios
            .iter()
            .position(|item| item["name"] == name)
            .expect("场景")
            % 3
            == part
    };
    for (index, scenario) in scenarios
        .iter()
        .enumerate()
        .filter(|(index, _)| index % 3 == part)
    {
        replay(&contract, index, scenario, &mut used).await;
    }
    let listed = DIFFERENCES.iter().filter(|(name, ..)| mine(name)).count();
    assert_eq!(used, listed, "有列出来却没有用到的差异");
}

#[tokio::test]
async fn scenarios_one() {
    part(0).await;
}

#[tokio::test]
async fn scenarios_two() {
    part(1).await;
}

#[tokio::test]
async fn scenarios_three() {
    part(2).await;
}

#[test]
fn attributes() {
    let expected = &load("config.json")["attributes"];
    let own = json!({
        "plugin_name": MANIFEST.name, "plugin_desc": MANIFEST.desc, "plugin_icon": MANIFEST.icon, "plugin_version": MANIFEST.version,
        "plugin_author": MANIFEST.author, "author_url": MANIFEST.author_url, "plugin_order": MANIFEST.order, "auth_level": MANIFEST.auth_level,
    });
    assert_eq!((MANIFEST.id, &own), (ID, expected));
}

#[test]
fn tracker_mappings() {
    for case in list(&load("config.json")["mappings"]) {
        let found = json!(parse_tracker_mappings(&text(&case["text"])));
        assert_eq!(found, case["result"], "{}", case["text"]);
    }
}

#[test]
fn forms() {
    let contract = load("config.json");
    let names: Vec<String> = list(&contract["form"]["downloaders"])
        .iter()
        .map(text)
        .collect();
    let own = form(&names);
    assert_eq!(Value::Array(own.conf), contract["form"]["conf"]);
    assert_eq!(Value::Object(own.model), contract["form"]["model"]);
    assert_eq!(
        Value::Array(form(&[]).conf),
        contract["form_without_downloaders"]
    );
}

/// 启用状态、定时服务与写回的配置。
#[tokio::test]
async fn configs() {
    let contract = load("config.json");
    for (index, case) in list(&contract["configs"]).iter().enumerate() {
        let mut disabled = Client::new("停用", Vec::new());
        disabled.conf = json!({"enabled": false});
        let h = Harness::new(
            &format!("dhelperconf{index}"),
            Setup {
                clients: vec![Client::new("下载器一", Vec::new()), disabled],
                config: case["config"].clone(),
                ..Setup::default()
            },
        )
        .await;
        let name = &case["name"];
        let saved = h.config().await;
        assert_eq!(json!(saved), case["saved"], "{name}");
        let cards = h.runtime.cards("installed").await.expect("插件列表");
        let states: Vec<Value> = cards
            .into_iter()
            .map(|card| card.into_value()["state"].clone())
            .collect();
        assert_eq!(json!(states), json!([case["state"]]), "{name}");
        // 没有启用的插件不登记定时服务。
        let jobs = h.scheduler.list();
        let registered = jobs
            .iter()
            .any(|job| job.id == Some(format!("{ID}_{SERVICE}")));
        assert_eq!(registered, case["services"] != json!([]), "{name}");
        if registered {
            let service = service(&Config::from_map(&saved), TimeZone::UTC).expect("定时服务");
            let shown = json!([{"id": service.id, "name": service.name, "trigger": service.trigger.to_string()}]);
            assert_eq!(shown, case["services"], "{name}");
        }
        h.finish().await;
    }
}

#[tokio::test]
async fn dashboards() {
    let contract = load("config.json");
    for (index, case) in list(&contract["dashboards"]).iter().enumerate() {
        let h = Harness::new(
            &format!("dhelperboard{index}"),
            Setup {
                clients: clients(&case["clients"]),
                config: case["config"].clone(),
                ..Setup::default()
            },
        )
        .await;
        let name = &case["name"];
        let metas = h.runtime.dashboard_meta();
        let metas: Vec<Value> = metas
            .iter()
            .map(|meta| json!({"key": meta["key"], "name": meta["name"]}))
            .collect();
        assert_eq!(json!(metas), case["metas"], "{name}");
        for key in list(&case["keys"]) {
            let key = text(&key);
            let mut found = h.runtime.dashboard(ID, &key).await.expect("组件");
            if !found.is_null() {
                found = json!({"cols": found["cols"], "attrs": found["attrs"], "elements": found["elements"]});
            }
            assert_eq!(found, case["shown"][&key], "{name} {key}");
        }
        h.finish().await;
    }
}
