//! 与原插件逐步对拍（工单 #105）。
//!
//! `contracts/signin/scenarios.json` 由 `scripts/export_signin_contract.py` 用 Python 的真实插件运行时加载官方 `AutoSignIn` 3.0.20、
//! `SiteRefresh` 1.2 与 thsrite 仓的 `AutoSignIn` 2.6.1 导出。名字里带“修正”的场景，原插件的结果不对，这里的结果写在
//! [`corrections_differ_only_where_stated`]；其余场景必须完全一致，只有 [`expected`] 里写明的几处按本插件的写法换算。

use mp_runtime::event::EventType;
use serde_json::{Map, Value, json};

use crate::support::{CONTRACT, GUARD, REFRESH, SIGN, TOKEN, World, installed};

/// 执行一步，返回与契约同形的结果。
pub async fn perform(world: &World, scene: &Value, step: &Value, wanted: &Value) -> Value {
    let mut shown = Value::Null;
    match step["kind"].as_str().unwrap() {
        "run" => world.run().await,
        "page" => shown = world.page().await,
        "event" => {
            let event = match step["event"].as_str().unwrap() {
                "SiteDeleted" => EventType::SiteDeleted,
                _ => EventType::PluginAction,
            };
            if !world.event(event, &step["data"]).await {
                shown = json!({"error": "ValueError"});
            }
            world.settle().await;
            if step["data"]["action"] == "site_refresh" {
                // 用例自己发的，不是签到插件发的。
                world.events.lock().unwrap().clear();
            }
        }
        "api" => {
            let (status, reply) = world.sign(&step["query"], Some(TOKEN)).await;
            shown = if status == 422 {
                json!({"missing": true})
            } else {
                reply
            };
        }
        "clock" => world.set_now(step["now"].as_str().unwrap()),
        "config" => {
            world.configure(SIGN, &step["config"]).await;
            if step["once"] == true {
                let count = wanted["messages"].as_array().unwrap().len();
                let done = |world: &World| world.message_count() >= count;
                world.until("立即运行一次", done).await;
                world.settle().await;
            }
        }
        kind => panic!("没有准备 {kind}"),
    }
    let (mut enabled, mut data, mut config) = (Map::new(), Map::new(), Map::new());
    for id in installed(scene) {
        enabled.insert(id.to_owned(), json!(world.enabled(id).await));
        data.insert(id.to_owned(), json!(world.data(id).await));
        config.insert(id.to_owned(), world.config(id).await);
    }
    json!({
        "shown": shown,
        "requests": world.sites.take_requests(),
        "messages": world.take_messages(),
        "events": std::mem::take(&mut *world.events.lock().unwrap()),
        "logins": world.sites.take_logins(),
        "enabled": enabled,
        "data": data,
        "config": config,
        "statistics": world.statistics().await,
    })
}

/// 逐层比较，列出不同的位置；对象不看键的次序。
pub fn differences(ours: &Value, wanted: &Value, at: &str, found: &mut Vec<String>) {
    match (ours, wanted) {
        (Value::Array(a), Value::Array(b)) if a.len() == b.len() => {
            for (index, (a, b)) in a.iter().zip(b).enumerate() {
                differences(a, b, &format!("{at}[{index}]"), found);
            }
        }
        (Value::Object(a), Value::Object(b)) if a.keys().all(|key| b.contains_key(key)) => {
            for (key, value) in b {
                let ours = a.get(key).unwrap_or(&Value::Null);
                differences(ours, value, &format!("{at}.{key}"), found);
            }
        }
        _ if ours == wanted => {}
        _ => found.push(format!("{at}\n  本插件：{ours}\n  原插件：{wanted}")),
    }
}

/// 原插件的结果换成本插件的写法：
///
/// - 宿主只排标题与段落，字段与页脚分别放进第一段与最后一段；
/// - 数据页的样式是自己写的，只核对结构、类名与文字；
/// - 自动登录之前先核对 Cookie，多一次首页请求，也多一份停手记录：两样在登录规则的用例里核对。
fn expected(result: &Value) -> Value {
    let mut result = result.clone();
    for message in result["messages"].as_array_mut().unwrap() {
        let rich = &message["rich"];
        if rich.is_null() {
            continue;
        }
        let fields = rich["fields"].as_array().unwrap().iter();
        let fields = fields.map(|field| {
            format!(
                "{}：{}",
                field[0].as_str().unwrap(),
                field[1].as_str().unwrap()
            )
        });
        let fields = fields.collect::<Vec<_>>().join("\n");
        let groups = rich["blocks"].as_array().unwrap().iter();
        let groups = groups.map(|block| json!({"title": block[0], "text": block[1]}));
        let mut blocks = vec![json!({"text": fields})];
        blocks.extend(groups);
        blocks.push(json!({"text": rich["footer"]}));
        message["rich"] = json!({"title": rich["title"], "blocks": blocks});
    }
    plain(&mut result);
    result
}

/// 去掉两边写法不同的部分。
fn plain(result: &mut Value) {
    if let Some(page) = result["shown"].as_array_mut() {
        for part in page.iter_mut().filter(|part| part["component"] == "style") {
            part["text"] = Value::Null;
        }
    }
    if let Some(data) = result["data"].get_mut(REFRESH) {
        data.as_object_mut().unwrap().remove(GUARD);
        result["requests"] = json!([]);
        result["statistics"] = json!({});
    }
}

fn corrected(scene: &Value) -> bool {
    scene["name"].as_str().unwrap().starts_with("修正：")
}

fn scenes() -> &'static Vec<Value> {
    CONTRACT["scenarios"].as_array().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn every_scene_matches_the_original() {
    let world = World::new("contract").await;
    let mut wrong = Vec::new();
    let mut compared = 0;
    for scene in scenes().iter().filter(|scene| !corrected(scene)) {
        world.seed(scene).await;
        for (index, step) in scene["steps"].as_array().unwrap().iter().enumerate() {
            let mut ours = perform(&world, scene, &step["step"], &step["result"]).await;
            plain(&mut ours);
            let wanted = expected(&step["result"]);
            let label = format!("{} 第 {index} 步 {}", scene["name"], step["step"]["kind"]);
            differences(&ours, &wanted, &label, &mut wrong);
            assert_eq!(*world.sites.missing.lock().unwrap(), [""; 0], "{label}");
            compared += 1;
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    let corrected = scenes().iter().filter(|scene| corrected(scene));
    let left: usize = corrected
        .map(|scene| scene["steps"].as_array().unwrap().len())
        .sum();
    assert_eq!(json!(compared + left), CONTRACT["meta"]["steps"]);
    world.finish().await;
}

/// 每个请求的方法与地址。
pub fn urls(result: &Value) -> Vec<String> {
    let requests = result["requests"].as_array().unwrap().iter();
    let text = |value: &Value| value.as_str().unwrap().to_owned();
    requests
        .map(|request| format!("{} {}", text(&request["method"]), text(&request["url"])))
        .collect()
}

/// 每条通知的正文，没有正文的用标题；签到通知只留各站点那几行。
pub fn told(result: &Value) -> Vec<String> {
    let messages = result["messages"].as_array().unwrap().iter();
    let texts =
        messages.filter_map(|message| message["text"].as_str().or(message["title"].as_str()));
    texts
        .map(|text| match text.find('【') {
            Some(at) if text.starts_with("全部") => text[at..].replace('\n', " "),
            _ => text.to_owned(),
        })
        .collect()
}

/// 修正的场景：每一步同时核对原插件的结果，两边确实不同。
#[tokio::test(flavor = "multi_thread")]
async fn corrections_differ_only_where_stated() {
    let world = World::new("corrected").await;
    for scene in scenes().iter().filter(|scene| corrected(scene)) {
        world.seed(scene).await;
        let (mut ours, mut original) = (Vec::new(), Vec::new());
        for step in scene["steps"].as_array().unwrap() {
            ours.push(perform(&world, scene, &step["step"], &step["result"]).await);
            original.push(&step["result"]);
        }
        check(scene["name"].as_str().unwrap(), &ours, &original);
    }
    world.finish().await;
}

fn logins(result: &Value) -> usize {
    result["logins"].as_array().unwrap().len()
}

#[expect(clippy::too_many_lines, reason = "逐个场景列出期望")]
fn check(name: &str, ours: &[Value], original: &[&Value]) {
    let (first, was) = (&ours[0], original[0]);
    match name {
        "修正：听听歌没有参数" => {
            // 原来把 Python 的错误原文当成失败原因。
            assert_eq!(
                told(first),
                ["【听听歌】签到失败，获取签到参数失败；未识别到登录状态"]
            );
            assert!(told(was)[0].contains("NoneType"));
            assert_eq!(first["requests"], was["requests"]);
        }
        "修正：彩虹岛没有题目" => {
            assert_eq!(
                told(first),
                ["【彩虹岛】签到失败，未获取到签到问题；未识别到登录状态"]
            );
            assert!(told(was)[0].contains("list index out of range"));
            assert_eq!(first["requests"], was["requests"]);
        }
        "修正：接着 2.6.1 的历史" => {
            // 2.6.1 的历史没有结果，3.0.20 看到就全部重签；当天已经做过的不再提交。
            let gamma = [
                "GET https://gamma.example/attendance.php",
                "GET https://gamma.example/",
            ];
            assert_eq!(urls(first), gamma);
            assert_eq!(urls(was).len(), 13);
            assert_eq!(told(first).len(), 1);
            let status = "签到失败，状态码：404！；未识别到登录状态";
            assert_eq!(told(first), [format!("【丙站】{status}")]);
        }
        "修正：U2 九点以前" => {
            // 原来因为登录正常就不再重试，九点以后再也不签，当天漏签。
            assert_eq!(told(first), told(was));
            assert_eq!(urls(first), urls(was));
            let day = "签到-2026-03-05";
            assert_eq!(first["data"][SIGN][day]["retry"], json!([5]));
            assert_eq!(was["data"][SIGN][day]["retry"], json!([]));
            assert_eq!(told(&ours[2]), ["【U2】签到成功"]);
            assert_eq!(urls(original[2]), [""; 0]);
        }
        "修正：只剩一组站点" => {
            // 原来任何一组空了就停用，另一组也不执行了。
            assert_eq!(first["config"], {
                let mut config = was["config"].clone();
                assert_eq!(config[SIGN]["enabled"], false);
                config[SIGN]["enabled"] = json!(true);
                config
            });
        }
        "修正：全部站点已删" => {
            // 原来把 `*` 当数字转换，出错后什么都没改。
            assert_eq!(was["shown"], json!({"error": "ValueError"}));
            assert_eq!(was["config"][SIGN]["sign_sites"], json!([1]));
            assert_eq!(first["shown"], Value::Null);
            let config = &first["config"][SIGN];
            assert_eq!(
                (&config["sign_sites"], &config["login_sites"]),
                (&json!([]), &json!([]))
            );
            assert_eq!(config["enabled"], false);
        }
        // 原来匹配不到时用最后一行的账号登录：拿别的站点的账号去试。
        "修正：没有匹配的账号" => {
            assert_eq!((logins(first), logins(was)), (0, 1));
            assert_eq!(was["logins"][0]["username"], "member-b");
        }
        // 原来只要是一部分就算匹配，写 `a` 的一行会用在一大半站点上。
        "修正：域名只对上一部分" => assert_eq!((logins(first), logins(was)), (0, 1)),
        // 原来不核对，签到页打不开也会去登录。
        "修正：Cookie 仍然有效" => {
            assert_eq!((logins(first), logins(was)), (0, 1));
            assert_eq!(urls(first), ["GET https://alpha.example/"]);
        }
        // 原来每收到一次就登录一次，密码不对也一直试。
        "修正：一天登录很多次" => {
            assert_eq!(ours.iter().map(logins).collect::<Vec<_>>(), [1, 0, 0]);
            assert_eq!(
                original.iter().map(|was| logins(was)).collect::<Vec<_>>(),
                [1; 3]
            );
        }
        // 原来拆出半截密码去登录，一定失败。
        "修正：密码里有竖线" => {
            assert_eq!((logins(first), logins(was)), (0, 1));
            assert_eq!(was["logins"][0]["password"], "half");
        }
        name => panic!("没有写期望：{name}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn manifest_and_form_match_the_original() {
    let world = World::new("form").await;
    let mut scene = scenes()[0].clone();
    scene["installed"] = json!([SIGN, REFRESH]);
    (scene["config"], scene["refresh"]) = (json!({}), json!({}));
    world.seed(&scene).await;
    let cards = world.runtime.cards("installed").await.unwrap();
    let cards: Vec<Value> = cards
        .into_iter()
        .map(mp_plugin::view::Card::into_value)
        .collect();
    let mut found = Vec::new();
    for id in [SIGN, REFRESH] {
        let plugin = &CONTRACT["plugins"][id];
        let card = cards.iter().find(|card| card["id"] == id).unwrap();
        for (key, wanted) in plugin["manifest"].as_object().unwrap() {
            assert_eq!(&card[key], wanted, "{key}");
        }
        assert_eq!(card["state"], false);
        let form = world.runtime.form(id).await.unwrap();
        assert_eq!(form["model"], plugin["model"]);
        let mut wanted = plugin["form"].clone();
        let rows = wanted[0]["content"].as_array_mut().unwrap();
        if id == SIGN {
            // “自动优选”靠另外两个没有移植的插件，去掉输入框；它的说明换成自动登录的说明。
            let inputs = rows[1]["content"].as_array_mut().unwrap();
            assert_eq!(
                inputs.pop().unwrap()["content"][0]["props"]["model"],
                "auto_cf"
            );
            let alert = &mut rows[5]["content"][0]["content"][0]["props"]["text"];
            assert!(alert.as_str().unwrap().starts_with("自动优选："));
            *alert =
                form["conf"][0]["content"][5]["content"][0]["content"][0]["props"]["text"].clone();
        }
        differences(&form["conf"], &wanted, id, &mut found);
    }
    // 站点选择框原来没有写宽度；自动更新的说明要写明停手规则。
    let known: Vec<&str> = found
        .iter()
        .map(|line| line.lines().next().unwrap())
        .collect();
    let wanted = [
        "AutoSignIn[0].content[2].content[0]",
        "AutoSignIn[0].content[3].content[0]",
        "SiteRefresh[0].content[2].content[0].content[0].props.text",
    ];
    assert_eq!(known, wanted, "{}", found.join("\n"));
    world.finish().await;
}
