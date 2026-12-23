//! 与原插件逐步对拍（工单 #101）。
//!
//! `contracts/plugin_identifiers/scenarios.json` 由 `scripts/export_plugin_identifiers_contract.py` 用 Python 的真实插件运行时
//! 加载原插件导出。名字里带“修正”的场景，原插件会误删、误改手写内容或写入不是识别词的东西，这里的结果写在
//! [`corrected`]；其余场景必须完全一致。

use crate::support::{File, LIMIT, World};
use mp_plugin_identifiers::{REMOTE, USYNC};
use serde_json::{Map, Value, json};

const OWN: [&str; 2] = ["# 我的识别词", "手写 => 改名"];
const MARK: &str = "#========以下识别词由 RemoteIdentifiers 插件添加========#";
const REPLACE: &str = "某剧 第二季 => 某剧 S02";
const OFFSET: &str = "第 <> 集 >> EP+12";
const BLOCK: &str = "某组屏蔽词";

fn contract() -> Value {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../contracts/plugin_identifiers/scenarios.json"
    );
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// 修正后的结果：第几步（从 0 数）之后的识别词；没有列出的步骤与原插件相同。
fn corrected(scene: &str) -> Vec<(usize, Vec<&'static str>)> {
    let [note, rule] = OWN;
    match scene {
        // 标记行之后手写的留着。
        "共享修正：手写在后面" => {
            vec![(2, vec![note, rule, MARK, REPLACE, BLOCK, "后来手写的"])]
        }
        // 只有整行相同才是标记行。
        "共享修正：提到插件名的一行" => {
            let own = "# 参考 RemoteIdentifiers 的写法";
            vec![(0, vec![own, note, rule, MARK, REPLACE, BLOCK])]
        }
        // 改过的一行归所有者，原来那行照常写回。
        "共享修正：手工改过一行" => {
            let edited = "某剧 第二季 => 某剧 S02 特别篇";
            vec![(2, vec![note, rule, MARK, edited, REPLACE, BLOCK])]
        }
        // 网页与空内容当作失败，原有的留着。
        "共享修正：大写的网页" => vec![(2, vec![note, rule, MARK, REPLACE, BLOCK])],
        "共享修正：空内容" => {
            let kept = vec![note, rule, MARK, REPLACE, BLOCK];
            vec![(2, kept.clone()), (3, kept.clone()), (4, kept)]
        }
        "共享修正：清单是空的" => {
            vec![(2, vec![note, rule, MARK, "# 剧集", REPLACE, OFFSET])]
        }
        // 手写的已经有了，不再写一遍，否则集数加两次。
        "共享修正：与手写的相同" => {
            vec![(0, vec![note, rule, OFFSET, MARK, "# 剧集", REPLACE])]
        }
        // 行尾的回车不是识别词的一部分。
        "共享修正：回车换行" => vec![(0, vec![note, rule, MARK, REPLACE, BLOCK])],
        // 手写的相同行不挪、不删。
        "订阅修正：与手写的相同" => {
            let with = vec!["甲", note, rule, "最后一行"];
            vec![
                (0, with.clone()),
                (1, with.clone()),
                (2, with),
                (3, vec![note, rule, "最后一行"]),
            ]
        }
        "订阅修正：没有同步过的订阅" => vec![(0, OWN.to_vec())],
        // 空行不写也不删。
        "订阅修正：空行" => vec![
            (0, vec!["甲", "乙", note, "", rule, ""]),
            (1, vec![note, "", rule, ""]),
        ],
        // 只撤下自己写的一行。
        "订阅修正：手工又加了一遍" => vec![(2, vec![note, rule, "甲"])],
        // 最后一个用它的订阅撤下时才删。
        "订阅修正：几个订阅共用一行" => vec![(2, vec!["共用", "乙", note, rule])],
        // 识别词清空就撤下，不留残留。
        "订阅修正：清空识别词" => vec![(1, OWN.to_vec()), (2, OWN.to_vec())],
        // 立即运行一次会把停用期间的改动补上。
        "订阅修正：停用期间改动" => vec![(5, vec!["甲改", note, rule])],
        name => panic!("没有说明的场景 {name}"),
    }
}

/// 修正后插件数据里的 `FullIdentifiers`，只列与原插件不同的步骤。
fn corrected_data(scene: &str, step: usize) -> Option<Value> {
    match (scene, step) {
        ("订阅修正：没有同步过的订阅", 0) => Some(json!({})),
        ("订阅修正：清空识别词", 1 | 2) => Some(json!({"FullIdentifiers": {}})),
        ("订阅修正：停用期间改动", 5) => {
            Some(json!({"FullIdentifiers": {"1": ["甲改"]}}))
        }
        _ => None,
    }
}

/// 期望收到的请求。
fn requests(scene: &str, step: usize, result: &Value) -> Vec<Value> {
    let mut requests = result["requests"].as_array().unwrap().clone();
    for request in &mut requests {
        // 令牌只经 HTTPS 发给 GitHub，场景里的地址都不是。
        request["authorization"] = Value::Null;
    }
    let refused = matches!(
        (scene, step),
        ("共享修正：大写的网页" | "共享修正：清单是空的", 2) | ("共享修正：空内容", 2 | 4)
    );
    // 当作失败的，像其他失败一样共试三次。
    let times = if refused { 3 } else { 1 };
    vec![requests; times].concat()
}

/// 执行一步；返回是否成功。
async fn perform(world: &World, plugin: &str, step: &Value) -> bool {
    let words = step["custom_words"].as_str();
    match step["kind"].as_str().unwrap() {
        "words" => world.set_words(&step["words"]).await,
        "files" => put_files(world, &step["files"]),
        "config" => {
            let config = step["config"].as_object().unwrap().clone();
            world.runtime.update_config(plugin, config).await.unwrap();
        }
        "run" => return world.sync(plugin).await,
        kind => {
            let id = step["id"].as_i64().unwrap();
            if kind == "subscribe" {
                world.subscribe(id, words).await;
            } else {
                world.unsubscribe(id).await;
            }
            if let Some(event) = step["event"].as_str() {
                assert!(world.event(event, id, words).await);
            }
        }
    }
    true
}

fn put_files(world: &World, files: &Value) {
    for (url, file) in files.as_object().unwrap() {
        let status = u16::try_from(file["status"].as_u64().unwrap()).unwrap();
        world.web.put(url, status, file["body"].as_str().unwrap());
    }
}

async fn observe(world: &World, plugin: &str) -> Value {
    let mut data = world.data(plugin).await;
    // 原插件没有的两项，见各自的测试。
    data.remove("SyncedIdentifiers");
    data.remove("HandwrittenIdentifiers");
    let config = world.runtime.store().config(plugin).await.unwrap();
    json!({"words": world.words().await, "data": data, "config": config})
}

async fn replay(plugin: &str, wanted_scenes: usize) {
    let contract = contract();
    let world = World::new(plugin).await;
    let mut count = 0;
    for scene in contract["scenarios"].as_array().unwrap() {
        if scene["plugin"] != plugin {
            continue;
        }
        count += 1;
        let name = scene["name"].as_str().unwrap();
        let corrected = if name.contains("修正") {
            corrected(name)
        } else {
            Vec::new()
        };
        world.seed(scene).await;
        *world.web.files.lock().unwrap() = std::collections::HashMap::<String, File>::new();
        put_files(&world, &scene["files"]);
        for (index, step) in scene["steps"].as_array().unwrap().iter().enumerate() {
            let (step, result) = (&step["step"], &step["result"]);
            let mut wanted = json!({
                "words": result["words"], "data": result["data"], "config": result["config"],
            });
            if let Some((_, words)) = corrected.iter().find(|(step, _)| *step == index) {
                assert_ne!(
                    wanted["words"],
                    json!(words),
                    "{name} 第 {index} 步没有差异"
                );
                wanted["words"] = json!(words);
            }
            if let Some(data) = corrected_data(name, index) {
                wanted["data"] = data;
            }
            let requests = requests(name, index, result);
            let failed = !perform(&world, plugin, step).await;
            let refused = requests.len() > result["requests"].as_array().unwrap().len();
            assert_eq!(
                failed,
                refused || result["error"] == true,
                "{name} 第 {index} 步"
            );
            // “立即运行一次”三秒后才执行。
            let reached = tokio::time::timeout(LIMIT, async {
                while world.web.requests.lock().unwrap().len() < requests.len()
                    || observe(&world, plugin).await != wanted
                {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
            });
            let once = step["config"]["onlyonce"] == true;
            if once && reached.await.is_err() || !once {
                assert_eq!(
                    observe(&world, plugin).await,
                    wanted,
                    "{name} 第 {index} 步"
                );
            }
            assert_eq!(world.web.take(), requests, "{name} 第 {index} 步");
            let waits = if requests.len() >= 3 && result["error"] == true {
                json!([5, 10])
            } else {
                json!([])
            };
            assert_eq!(result["waits"], waits, "{name} 第 {index} 步");
        }
    }
    assert_eq!(count, wanted_scenes);
    world.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_words_follow_the_original() {
    replay("RemoteIdentifiers", 19).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscription_words_follow_the_original() {
    replay("USyncIdentifiers", 12).await;
}

/// 登记信息、表单与定时任务同原插件。
#[tokio::test]
async fn the_forms_are_the_original_ones() {
    let contract = contract();
    let world = World::new("forms").await;
    for manifest in [&REMOTE, &USYNC] {
        let wanted = &contract["plugins"][manifest.id];
        let shown = json!({
            "plugin_name": manifest.name, "plugin_desc": manifest.desc, "plugin_icon": manifest.icon,
            "plugin_version": manifest.version, "plugin_author": manifest.author,
            "author_url": manifest.author_url, "plugin_order": manifest.order,
            "auth_level": manifest.auth_level,
        });
        assert_eq!(shown, wanted["manifest"]);
        world
            .install(manifest.id, manifest.id, &Value::Object(Map::new()))
            .await;
        world.runtime.reload(manifest.id).await.unwrap();
        let form = world.runtime.form(manifest.id).await.unwrap();
        assert_eq!(form["conf"], wanted["form"], "{}", manifest.id);
        assert_eq!(form["model"], wanted["model"], "{}", manifest.id);
    }
    // 默认停用，没有定时任务。
    assert!(world.scheduler.list().is_empty());
    let config = json!({"enable": true}).as_object().unwrap().clone();
    let done = world
        .runtime
        .update_config("RemoteIdentifiers", config)
        .await;
    done.unwrap();
    let service = &contract["plugins"]["RemoteIdentifiers"]["services"][0];
    let job = world.scheduler.list().remove(0);
    assert_eq!(
        job.id.as_deref(),
        Some("RemoteIdentifiers_RemoteIdentifiers")
    );
    assert_eq!(json!(job.name), service["name"]);
    let next = world
        .scheduler
        .next_run_time("RemoteIdentifiers_RemoteIdentifiers");
    assert_eq!(next.unwrap().to_string(), "2026-01-05T20:30:00Z");
    world.finish().await;
}
