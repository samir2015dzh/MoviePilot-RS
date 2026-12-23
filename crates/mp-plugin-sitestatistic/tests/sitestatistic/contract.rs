//! 与原插件逐步对拍（工单 #104）。
//!
//! `contracts/site_statistic/scenarios.json` 由 `scripts/export_site_statistic_contract.py` 用 Python 的真实插件运行时加载
//! 原插件导出。名字里带“修正”的场景，原插件的结果不对，这里的结果写在 [`corrections_differ_only_where_stated`]；
//! 其余场景必须完全一致。

use std::sync::atomic::Ordering;

use serde_json::{Value, json};

use crate::support::{ID, World, contract};

/// 执行一步，返回与契约同形的结果。
async fn perform(world: &World, step: &Value, refreshes: u64) -> Value {
    let shown = match step["kind"].as_str().unwrap() {
        "page" => world.page().await,
        "dashboard" => world.dashboard().await,
        "event" => {
            assert!(world.event(&step["site_id"]).await);
            Value::Null
        }
        "api" => {
            let (status, reply) = world
                .refresh(step["user"].as_str().unwrap(), &step["query"])
                .await;
            json!({"status": status, "json": reply})
        }
        "rows" => {
            world.set_rows(&step["rows"]).await;
            Value::Null
        }
        "clock" => {
            world.set_now(step["now"].as_str().unwrap());
            Value::Null
        }
        "config" => {
            world.configure(&step["config"]).await;
            if refreshes > 0 {
                let started = |world: &World| world.sites.refreshed.load(Ordering::SeqCst) > 0;
                world.until("立即运行一次", started).await;
            }
            Value::Null
        }
        kind => panic!("没有准备 {kind}"),
    };
    let cards = world.runtime.cards("installed").await.unwrap();
    let card = cards.into_iter().next().unwrap().into_value();
    json!({
        "shown": shown,
        "messages": world.take_messages(),
        "refreshed": world.sites.refreshed.swap(0, Ordering::SeqCst),
        "enabled": card["state"],
        "data": world.data().await,
        "config": world.runtime.store().config(ID).await.unwrap(),
    })
}

/// 逐层比较，出错时指出具体位置。
fn same(ours: &Value, wanted: &Value, at: &str) {
    match (ours, wanted) {
        (Value::Array(a), Value::Array(b)) if a.len() == b.len() => {
            for (index, (a, b)) in a.iter().zip(b).enumerate() {
                same(a, b, &format!("{at}[{index}]"));
            }
        }
        (Value::Object(a), Value::Object(b)) if a.keys().eq(b.keys()) => {
            for (key, value) in a {
                same(value, &b[key], &format!("{at}.{key}"));
            }
        }
        _ => assert_eq!(ours, wanted, "{at}"),
    }
}

fn corrected(scene: &Value) -> bool {
    scene["name"].as_str().unwrap().starts_with("修正：")
}

async fn world(label: &str, contract: &Value) -> World {
    World::new(label, contract["api_token"].as_str().unwrap()).await
}

#[tokio::test(flavor = "multi_thread")]
async fn every_scene_matches_the_original() {
    let contract = contract();
    let world = world("st_contract", &contract).await;
    let scenes = contract["scenarios"].as_array().unwrap();
    let mut compared = 0;
    for scene in scenes.iter().filter(|scene| !corrected(scene)) {
        world.seed(scene).await;
        for (index, step) in scene["steps"].as_array().unwrap().iter().enumerate() {
            let refreshes = step["result"]["refreshed"].as_u64().unwrap();
            let result = perform(&world, &step["step"], refreshes).await;
            let label = format!("{} 第 {index} 步 {}", scene["name"], step["step"]);
            for (key, wanted) in step["result"].as_object().unwrap() {
                same(&result[key], wanted, &format!("{label}：{key}"));
            }
            compared += 1;
        }
    }
    let corrected = scenes.iter().filter(|scene| corrected(scene));
    let left: usize = corrected
        .map(|scene| scene["steps"].as_array().unwrap().len())
        .sum();
    assert_eq!(json!(compared + left), contract["meta"]["steps"]);
    world.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn manifest_and_form_match_the_original() {
    let contract = contract();
    let world = world("st_form", &contract).await;
    let mut scene = contract["scenarios"][0].clone();
    scene["config"] = json!({});
    world.seed(&scene).await;
    let form = world.runtime.form(ID).await.unwrap();
    assert_eq!(form["conf"], contract["plugin"]["form"]);
    assert_eq!(form["model"], contract["plugin"]["model"]);
    let cards = world.runtime.cards("installed").await.unwrap();
    let card = cards.into_iter().next().unwrap().into_value();
    for (key, wanted) in contract["plugin"]["manifest"].as_object().unwrap() {
        assert_eq!(&card[key], wanted, "{key}");
    }
    assert_eq!(card["state"], false);
    world.finish().await;
}

/// 组件树里的文字与图表，按出现的次序。
fn texts(tree: &Value) -> Vec<Value> {
    match tree {
        Value::Array(items) => items.iter().flat_map(texts).collect(),
        Value::Object(item) if item.get("component") == Some(&json!("VApexChart")) => {
            let props = &item["props"];
            let options = &props["options"];
            vec![json!([
                options["title"]["text"],
                options["labels"],
                props["series"]
            ])]
        }
        Value::Object(item) => {
            let own = item.get("text").cloned().into_iter();
            own.chain(item.get("content").into_iter().flat_map(texts))
                .collect()
        }
        _ => Vec::new(),
    }
}

/// 只留四张卡片的数字与两张图。
fn summary(page: &Value) -> Vec<Value> {
    let texts = texts(page);
    let numbers = [1, 3, 5, 7].map(|index| texts[index].clone());
    let charts = texts.into_iter().filter(Value::is_array);
    numbers.into_iter().chain(charts).collect()
}

/// 页面明细表的行数。
fn rows(page: &Value) -> usize {
    let content = page[0]["content"].as_array().unwrap();
    let table = &content.last().unwrap()["content"][0];
    table["content"][1]["content"].as_array().unwrap().len()
}

/// 通知里各部分的正文，不含分隔线。
fn notice(result: &Value) -> Vec<String> {
    let text = result["messages"][0]["text"].as_str().unwrap_or_default();
    let parts = text.split("\n————————————");
    let parts = parts.map(|part| part.trim().replace('\n', " "));
    parts.filter(|part| !part.is_empty()).collect()
}

/// 修正的场景：每一步同时核对原插件的结果，两边确实不同。
#[tokio::test(flavor = "multi_thread")]
async fn corrections_differ_only_where_stated() {
    let contract = contract();
    let world = world("st_corrected", &contract).await;
    let scenes = contract["scenarios"].as_array().unwrap();
    for scene in scenes.iter().filter(|scene| corrected(scene)) {
        world.seed(scene).await;
        let name = scene["name"].as_str().unwrap();
        let (mut ours, mut original) = (Vec::new(), Vec::new());
        for step in scene["steps"].as_array().unwrap() {
            ours.push(perform(&world, &step["step"], 0).await);
            original.push(&step["result"]);
        }
        check(name, &ours, &original);
    }
    world.finish().await;
}

#[expect(clippy::too_many_lines, reason = "逐个场景列出期望")]
fn check(name: &str, ours: &[Value], original: &[&Value]) {
    match name {
        "修正：两个站点同名" => {
            // 原来乙减的是甲的读数（或反过来），通知里也只剩一个。
            let day = "2026-01-05";
            let page = |upload: Value, download: Value| {
                vec![
                    json!("940.0G"),
                    json!("13.0G"),
                    json!("36.0"),
                    json!("9.0T"),
                    upload,
                    download,
                ]
            };
            assert_eq!(
                summary(&ours[0]["shown"]),
                page(
                    json!([
                        format!("上传增量（{day}）共 13.0 GB"),
                        ["同名", "同名", "丙站"],
                        [10.0, 2.0, 1.0]
                    ]),
                    json!([
                        format!("下载增量（{day}）共 2.0 GB"),
                        ["同名", "同名"],
                        [1.0, 1.0]
                    ])
                )
            );
            assert_eq!(
                summary(&original[0]["shown"])[4],
                json!([
                    format!("上传增量（{day}）共 3.0 GB"),
                    ["同名", "丙站"],
                    [2.0, 1.0]
                ])
            );
            assert_eq!(
                notice(&ours[1]),
                [
                    "【汇总】 总上传：13.0G 总下载：2.0G",
                    "【同名】 上传量：10.0G 下载量：1.0G",
                    "【同名】 上传量：2.0G 下载量：1.0G",
                    "【丙站】 上传量：1.0G 下载量：0.0B",
                ]
            );
        }
        "修正：同一天两条读数" => {
            let wanted = ["1.52T", "307.0G", "24.0", "6.0T"].map(|text| json!(text));
            assert_eq!(summary(&ours[0]["shown"])[..4], wanted);
            assert_eq!(rows(&ours[0]["shown"]), 2);
            assert_eq!(rows(&original[0]["shown"]), 4);
            assert_eq!(
                notice(&ours[2]),
                [
                    "【汇总】 总上传：1.52T 总下载：307.0G",
                    "【甲站】 上传量：1.5T 下载量：300.0G",
                    "【乙站】 上传量：20.0G 下载量：7.0G",
                ]
            );
        }
        "修正：上传量相同" => {
            let parts = notice(&ours[1]);
            assert_eq!(
                parts,
                [
                    "【汇总】 总上传：40.0T 总下载：3.0T",
                    "【甲站】 上传量：20.0T 下载量：1.0T",
                    "【乙站】 上传量：20.0T 下载量：2.0T",
                ]
            );
            assert_eq!(notice(original[1]), parts[..2]);
        }
        "修正：非数" => {
            assert_eq!(original[0]["shown"], json!({"error": "ValueError"}));
            assert_eq!(
                texts(&ours[1]["shown"]["elements"])[..],
                [
                    json!(["上传增量（2026-01-05）共 2.0 GB", ["乙站"], [2.0]]),
                    json!(["下载增量（2026-01-05）共 0 GB", [], []]),
                ]
            );
            assert_eq!(rows(&ours[0]["shown"]), 2);
            assert_eq!(
                notice(&ours[2]),
                [
                    "【汇总】 总上传：2.0G 总下载：0.0B",
                    "【乙站】 上传量：2.0G 下载量：0.0B",
                ]
            );
        }
        "修正：没有登录成功" => {
            assert_eq!(original[0]["shown"]["json"]["success"], true);
            let message =
                "站点 a.example 刷新数据失败：未获取到站点用户信息，请检查 Cookie 是否有效";
            assert_eq!(
                ours[0]["shown"],
                json!({"status": 200, "json": {"success": false, "message": message, "data": null}})
            );
        }
        "修正：密钥只在请求头里" => {
            assert_eq!(original[0]["shown"]["status"], 422);
            let reply = &ours[0]["shown"];
            assert_eq!(reply["status"], 200);
            assert_eq!(reply["json"]["message"], "站点 a.example 刷新成功");
        }
        name => panic!("没有说明的场景 {name}"),
    }
}
