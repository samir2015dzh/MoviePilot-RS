//! 与 Python 的聊天交互逐步对拍（`contracts/interaction`），以及与 Python 有意不同的行为。

mod support;

use mp_interaction::media::parse_callback;
use mp_interaction::title::{is_link, is_media_title_like};
use serde_json::{Value, json};
use support::Stage;

fn contract(name: &str) -> Value {
    let path = format!(
        "{}/../../contracts/interaction/{name}.json",
        env!("CARGO_MANIFEST_DIR")
    );
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

async fn play(case: &Value) -> Vec<Value> {
    let stage = Stage::new(case);
    let mut session = "none".to_owned();
    let mut outputs = Vec::new();
    for (index, step) in case["steps"].as_array().unwrap().iter().enumerate() {
        if let Some(member) = step.get("member") {
            *stage.world.member.lock().unwrap() = member.clone();
        }
        let mut output = json!({});
        if let Some(command) = step.get("command") {
            let context = mp_interaction::context::Context {
                channel: None,
                source: None,
                userid: Value::Null,
                username: None,
                message_id: Value::Null,
                chat_id: None,
            };
            let result = stage.commands.dispatch(&context, command.as_str().unwrap());
            output["result"] = result.unwrap_or_else(|error| json!({"error": error}));
        } else {
            stage.send(index, step, &session).await;
        }
        output["output"] = stage.output(&mut session).await;
        outputs.push(output);
    }
    outputs
}

/// 站点列表里没有“更新 Cookie”的按钮与说明（#118），其余与 Python 相同。
fn without_login(value: &Value) -> Value {
    match value {
        Value::Array(items) => items
            .iter()
            .filter(|item| {
                let data = item["callback_data"].as_str().unwrap_or_default();
                !(data.starts_with("sites:") && data.ends_with(":cookie"))
            })
            .map(without_login)
            .collect(),
        Value::Object(items) => items
            .iter()
            .map(|(key, value)| (key.clone(), without_login(value)))
            .collect(),
        Value::String(text) => {
            json!(text.replace("`cookie <id> <username> <password> [2fa]`、", ""))
        }
        _ => value.clone(),
    }
}

/// “重新生成计划”按钮比契约多要求重新规划（官方版 v3.3.6 起），其余与 Python 相同。
fn with_regenerate(step: &Value, mut wanted: Value) -> Value {
    if step["callback"]
        .as_str()
        .is_some_and(|data| data.starts_with("transfer_regenerate_"))
        && let Some(output) = wanted["output"].as_array_mut()
    {
        for call in output
            .iter_mut()
            .filter_map(|item| item.get_mut("call"))
            .filter(|call| call["name"] == json!("redo"))
        {
            call["regenerate"] = json!(true);
        }
    }
    wanted
}

#[tokio::test]
async fn dialogs_match_python() {
    let contract = contract("dialogs");
    let dialogs = contract["dialogs"].as_array().unwrap();
    let (mut steps, mut failures) = (0, Vec::new());
    for case in dialogs {
        let actual = play(case).await;
        for (step, actual) in case["steps"].as_array().unwrap().iter().zip(actual) {
            steps += 1;
            let wanted = with_regenerate(step, without_login(step));
            for key in ["output", "result"] {
                if wanted.get(key) != actual.get(key) {
                    failures.push(format!(
                        "{} {:?}\n  Python {}\n  Rust   {}",
                        case["name"],
                        step.get("text").or(step.get("callback")),
                        wanted[key],
                        actual[key]
                    ));
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} 处不同：\n{}",
        failures.len(),
        failures.join("\n")
    );
    assert_eq!(contract["meta"]["count"], json!(dialogs.len()));
    assert_eq!(contract["meta"]["steps"], json!(steps));
}

#[tokio::test]
async fn titles_and_commands_match_python() {
    let contract = contract("titles");
    for case in contract["titles"].as_array().unwrap() {
        let text = case["text"].as_str().unwrap();
        assert_eq!(json!(is_media_title_like(text)), case["title"], "{text:?}");
        assert_eq!(json!(is_link(text)), case["link"], "{text:?}");
    }
    for case in contract["callbacks"].as_array().unwrap() {
        let parsed = parse_callback(case["data"].as_str().unwrap());
        assert_eq!(parsed.is_some(), !case["result"].is_null(), "{case}");
        if let Some(parsed) = parsed {
            // 空的会话编号与没有编号相同。
            let id = parsed.id.unwrap_or_default();
            let expected = &case["result"];
            assert_eq!(id, expected[0].as_str().unwrap_or_default(), "{case}");
            assert_eq!(
                json!([parsed.action, parsed.index]),
                json!([expected[1], expected[2]]),
                "{case}"
            );
        }
    }
    let stage = Stage::new(&scene("telegram", &Value::Null, &json!({})));
    assert_eq!(json!(stage.commands.items()), contract["commands"]);
    assert_eq!(json!(stage.commands.menu()), contract["menu"]);
}

fn scene(channel: &str, member: &Value, world: &Value) -> Value {
    json!({"channel": channel, "source": "电报", "userid": 1001, "member": member, "world": world,
           "resolved_dirs": {}, "resolved_domains": {"1": "s1.example"}})
}

fn admin() -> Value {
    json!({"status": "approved", "admin": true})
}

fn sites() -> Value {
    json!([{"id": 1, "name": "甲站", "is_active": true, "cookie": "", "render": 0}])
}

/// 依次发送文本，返回每一步的输出。
async fn talk(stage: &Stage, steps: &[Value]) -> Vec<Value> {
    let mut session = "none".to_owned();
    let mut outputs = Vec::new();
    for (index, step) in steps.iter().enumerate() {
        stage.send(index, step, &session).await;
        outputs.push(stage.output(&mut session).await);
    }
    outputs
}

fn text(text: &str) -> Value {
    json!({"text": text})
}

/// 输出中第一条消息的标题。
fn title(output: &Value) -> &str {
    output
        .as_array()
        .unwrap()
        .iter()
        .find_map(|item| item["post"]["title"].as_str())
        .unwrap()
}

#[tokio::test]
async fn binding_codes_stay_in_private_chats_and_out_of_records() {
    let code = "Ab3dEf6hIj9kLm2nOp5qRs8t";
    let stage = Stage::new(&scene("Telegram", &admin(), &json!({})));
    let group = json!({"text": format!("绑定账号 {code}"), "chat": "-100"});
    let steps = [
        group,
        text(&format!("“绑定账号 {code}”")),
        text(&format!("#绑定账号{code}")),
        text(code),
        text(&format!("帮我 绑定账号 {code}")),
    ];
    let outputs = talk(&stage, &steps).await;
    for output in &outputs {
        assert!(!output.to_string().contains(code), "{output}");
        assert!(!output.to_string().contains("record"), "{output}");
        assert_eq!(output.as_array().unwrap().len(), 1, "{output}");
    }
    assert!(title(&outputs[0]).starts_with("关联码只能在与机器人的私聊里使用"));
    assert_eq!(outputs[0][0]["post"]["private_delivery"], true);
    assert!(title(&outputs[1]).starts_with("关联码无效"));
    assert!(title(&outputs[3]).starts_with("请登录 MoviePilot"));
    let web = Stage::new(&scene("Web", &admin(), &json!({})));
    let output = talk(&web, &[text(&format!("绑定账号 {code}"))]).await;
    assert!(title(&output[0]).starts_with("关联码请发给"));
    assert!(!output[0].to_string().contains(code));
}

#[tokio::test]
async fn site_logins_are_not_recorded_or_searched() {
    let world = json!({"sites": sites()});
    let stage = Stage::new(&scene("Telegram", &admin(), &world));
    let outputs = talk(
        &stage,
        &[
            text("/sites cookie 1 user hunter2"),
            json!({"callback": "sites:{id}:cookie"}),
            text("cookie 1 user hunter2 123456"),
            text("cookie x user hunter2"),
            text("退出"),
            text("cookie 1 user hunter2"),
        ],
    )
    .await;
    for (index, output) in outputs.iter().enumerate() {
        for item in output.as_array().unwrap() {
            assert!(!item.to_string().contains("hunter2"), "{index} {item}");
            assert!(item.get("call").is_none(), "{index} {item}");
        }
    }
    // 照旧写法发来的只得到说明；从前消息里留下的按钮只是重新显示列表。
    let hint = "已不支持用账号密码更新 Cookie，请用 CookieCloud 同步，或在站点编辑里粘贴 Cookie";
    for index in [0, 2, 3, 5] {
        assert!(outputs[index].to_string().contains(hint), "{index}");
    }
    assert!(!outputs[1].to_string().contains("password"));
    assert_eq!(title(&outputs[5]), hint);
    // 普通成员误发时也不会当作片名搜索。
    let member = json!({"status": "approved", "admin": false, "permissions": {"search": true}});
    let stage = Stage::new(&scene("Telegram", &member, &json!({})));
    let output = talk(&stage, &[text("cookie 1 user hunter2")]).await;
    assert_eq!(title(&output[0]), "此命令需要管理员授权。");
}

#[tokio::test]
async fn revoked_members_cannot_run_queued_commands() {
    let stage = Stage::new(&scene("Telegram", &admin(), &json!({"sites": sites()})));
    let context = |userid: Value| mp_interaction::context::Context {
        channel: mp_interaction::context::ChatChannel::from_value("Telegram"),
        source: Some("电报".into()),
        userid,
        username: None,
        message_id: Value::Null,
        chat_id: None,
    };
    let mut session = String::new();
    *stage.world.member.lock().unwrap() = json!({"status": "disabled"});
    stage
        .commands
        .publish(&context(json!(1001)), "/cookiecloud", None);
    let output = stage.output(&mut session).await;
    assert_eq!(title(&output), "此命令需要管理员授权。");
    assert_eq!(output.as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn buttons_only_work_for_the_owner_of_the_session() {
    let stage = Stage::new(&scene("Telegram", &admin(), &json!({"sites": sites()})));
    let mut session = String::new();
    stage.send(0, &text("/sites"), "").await;
    stage.output(&mut session).await;
    let context = |userid: i64, source: &str| mp_interaction::context::Context {
        channel: mp_interaction::context::ChatChannel::from_value("Telegram"),
        source: Some(source.into()),
        userid: json!(userid),
        username: None,
        message_id: Value::Null,
        chat_id: None,
    };
    let mut unused = String::new();
    for (userid, source) in [(1002, "电报"), (1001, "另一个")] {
        let data = format!("sites:{session}:refresh");
        let handled = stage
            .commands
            .sites()
            .callback(&context(userid, source), &data)
            .await;
        assert_eq!(handled, Ok(true));
        let output = stage.output(&mut unused).await;
        assert_eq!(title(&output), "站点交互已失效，请重新发送 /sites");
    }
}

#[tokio::test]
async fn unavailable_features_and_failures_are_reported() {
    let world = json!({
        "plugins": false, "broken": true, "cannot_restart": "当前运行环境不支持重启操作！",
    });
    let stage = Stage::new(&scene("Telegram", &admin(), &world));
    let steps = [
        text("/restart"),
        json!({"callback": "[PLUGIN]demo|x"}),
        text("/downloading"),
    ];
    let outputs = talk(&stage, &steps).await;
    let titles: Vec<&str> = outputs.iter().map(title).collect();
    let failed = "操作失败，请稍后重试";
    assert_eq!(
        titles,
        ["当前运行环境不支持重启操作！", "暂不支持插件操作", failed]
    );
    assert_eq!(
        outputs[2][1]["alert"],
        json!(["执行命令 /downloading 出错", "下载器连接失败"])
    );

    // 请求重启时才发现不能重启。
    let world = json!({"refused": "进程管理器没有响应"});
    let stage = Stage::new(&scene("Telegram", &admin(), &world));
    let outputs = talk(&stage, &[text("/restart")]).await;
    let posts: Vec<&Value> = outputs[0]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item.get("post"))
        .map(|post| &post["title"])
        .collect();
    assert_eq!(posts, ["系统正在重启，请耐心等候！", "进程管理器没有响应"]);
}

#[tokio::test]
async fn web_users_are_limited_by_their_own_permissions() {
    let member = json!({"status": "approved", "admin": false, "permissions": {"search": false, "subscribe": true}});
    let stage = Stage::new(&scene(
        "Web",
        &member,
        &json!({"medias": [{"type": "电影", "title": "甲", "year": "2020", "tmdb_id": 1}]}),
    ));
    let outputs = talk(&stage, &[text("搜索 甲片"), text("订阅 甲片")]).await;
    assert_eq!(
        title(&outputs[0]),
        "当前渠道成员未获授权使用搜索能力，请联系管理员调整权限"
    );
    assert!(title(&outputs[1]).starts_with("【甲片】共找到1条"));
}
