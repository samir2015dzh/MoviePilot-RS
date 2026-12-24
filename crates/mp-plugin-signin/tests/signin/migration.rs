//! 所有者现用的是 thsrite 仓的 2.6.1：它留下的配置与数据要能接着用，退回去时它也要读得出这里写下的。

use serde_json::{Value, json};

use crate::contract::{perform, told, urls};
use crate::support::{CONTRACT, SIGN, World, scene};

const DAY: &str = "签到-2026-03-05";

/// 组件树里的文字。
fn texts(tree: &Value) -> Vec<String> {
    match tree {
        Value::Array(items) => items.iter().flat_map(texts).collect(),
        Value::Object(item) => {
            let own = item.get("text").and_then(Value::as_str).map(str::to_owned);
            own.into_iter()
                .chain(item.get("content").into_iter().flat_map(texts))
                .collect()
        }
        _ => Vec::new(),
    }
}

/// 2.6.1 执行两天以后留下的库。
fn owners() -> (Value, Value) {
    let mut scene = scene(&CONTRACT["old"]["scenarios"], "所有者的数据");
    let steps = scene["steps"].as_array().unwrap();
    let left = steps.last().unwrap()["result"].clone();
    scene["now"] = json!("2026-03-05T12:00:00");
    scene["config"] = left["config"][SIGN].clone();
    scene["data"] = left["data"][SIGN].clone();
    (scene, left)
}

#[tokio::test(flavor = "multi_thread")]
async fn the_owners_day_goes_on_without_signing_twice() {
    let world = World::new("owner").await;
    let (scene, left) = owners();
    // 契约里确实是 2.6.1 的样子：没有结果，也没有通知样式这一项。
    assert_eq!(
        scene["data"][DAY],
        json!({"do": [1, 2, 3, 5, 8], "retry": [3]})
    );
    assert_eq!(scene["config"].get("rich_notify"), None);
    world.seed(&scene).await;
    // 配置原样留下，只多了通知样式。
    let mut config = left["config"][SIGN].clone();
    config["rich_notify"] = json!(true);
    assert_eq!(world.config(SIGN).await, config);
    assert_eq!(json!(world.data(SIGN).await), scene["data"]);

    let page = texts(&world.page().await);
    for text in [
        "甲站",
        "乙站",
        "丙站",
        "U2",
        "学校",
        "签到成功（历史结果未确认）",
        "签到失败，Cookie已失效！",
        "模拟登录成功",
    ] {
        assert!(page.iter().any(|shown| shown == text), "{text}：{page:?}");
    }
    assert!(!page.iter().any(|shown| shown.contains("暂无签到数据")));

    let run = json!({"kind": "run"});
    let first = perform(&world, &scene, &run, &Value::Null).await;
    // 只重试失败的丙站，签到与登录各沿用同一次结果。
    assert_eq!(
        urls(&first),
        [
            "GET https://gamma.example/attendance.php",
            "GET https://gamma.example/"
        ]
    );
    let today = &first["data"][SIGN][DAY];
    assert_eq!(
        (&today["do"], &today["retry"]),
        (&json!([1, 2, 3, 5, 8]), &json!([3]))
    );
    // 当天的明细接着写，前一天的不动。
    let (before, after) = (&scene["data"]["3月5日"], &first["data"][SIGN]["3月5日"]);
    let before = before.as_array().unwrap();
    assert_eq!(&after.as_array().unwrap()[..before.len()], before);
    assert_eq!(first["data"][SIGN]["3月4日"], scene["data"]["3月4日"]);
    assert_eq!(
        first["data"][SIGN]["签到-2026-03-04"],
        scene["data"]["签到-2026-03-04"]
    );

    // 第二天全部重新签到。
    world.set_now("2026-03-06T10:00:00");
    let next = perform(&world, &scene, &run, &Value::Null).await;
    let asked = urls(&next);
    for host in ["alpha", "beta", "gamma"] {
        assert!(
            asked.contains(&format!("GET https://{host}.example/attendance.php")),
            "{asked:?}"
        );
    }
    assert_eq!(
        next["data"][SIGN]["签到-2026-03-06"]["do"],
        json!([1, 2, 3, 5, 8])
    );
    world.finish().await;
}

/// 切换后看得到的变化：同样的站点页面，2.6.1 与这里各说什么。与 crate 说明里的表逐行对应。
#[tokio::test(flavor = "multi_thread")]
async fn what_changes_after_switching() {
    let world = World::new("switch").await;
    let changes: [(&str, &[&str], &[&str]); 6] = [
        // 2.6.1 只要登录着就报成功；这里要看到完成提示。
        (
            "通用签到",
            &["【甲站】签到成功 【乙站】签到成功 【丙站】签到失败，Cookie已失效！"],
            &[
                "【乙站】登录成功，签到未确认 【甲站】签到成功 【丙站】签到失败，状态码：404！；Cookie已失效 Cookie 已失效的站点请用 CookieCloud 同步，或手动更新 Cookie。",
            ],
        ),
        // 2.6.1 看不出登录状态就说失效；这里要看到登录表单。
        (
            "登录",
            &[
                "【甲站】模拟登录成功 【乙站】模拟登录失败，Cookie已失效！ 【丙站】模拟登录失败，状态码：502！",
            ],
            &[
                "【甲站】模拟登录成功 【乙站】模拟登录失败，未识别到登录状态 【丙站】模拟登录失败，状态码：502！",
            ],
        ),
        // pterclub.net 在 2.6.1 里走通用签到；这里走专用签到，接口打不开时再确认登录。
        (
            "猫站",
            &["【猫站】签到成功"],
            &["【猫站】签到失败，请检查站点连通性；无法打开网站！"],
        ),
        // 2.6.1 看到奖励文字就算成功；这里还要回读到已签到。
        (
            "彩虹岛",
            &["【彩虹岛】签到成功"],
            &["【彩虹岛】签到失败，未确认签到结果；无法打开网站！"],
        ),
        (
            "天空：验证码不对",
            &["【天空】签到失败：验证码错误"],
            &["【天空】登录成功，签到未确认"],
        ),
        (
            "U2 九点以前",
            &["【U2】签到失败，9点前不签到"],
            &["【U2】签到失败，9点前不签到；无法打开网站！"],
        ),
    ];
    for (name, before, after) in changes {
        let mut scene = scene(&CONTRACT["old"]["scenarios"], name);
        assert_eq!(told(&scene["steps"][0]["result"]), before, "{name}");
        if name.starts_with("天空") {
            scene["web"]["GET https://hdsky.me/"] = scene["web"]["GET https://hdsky.me"].clone();
        }
        world.seed(&scene).await;
        let ours = perform(&world, &scene, &json!({"kind": "run"}), &Value::Null).await;
        assert_eq!(told(&ours), after, "{name}");
    }
    world.finish().await;
}

/// 退回 2.6.1：配置与数据用这里会写下的（与 3.0.20 相同，由逐步对拍保证），由真实的 2.6.1 加载。
#[test]
fn going_back_to_the_old_version() {
    let rollback = &CONTRACT["old"]["rollback"];
    let picked = scene(rollback, "逐个选择的站点");
    assert_eq!(picked["config"]["rich_notify"], json!(true));
    let mut kept = picked["config"].clone();
    kept.as_object_mut().unwrap().remove("rich_notify");
    for step in picked["steps"].as_array().unwrap() {
        let result = &step["result"];
        // 不认识的通知样式被它忽略并去掉，其余一样；当天签过的不再签。
        assert_eq!(result["config"][SIGN], kept);
        assert_eq!(result["enabled"][SIGN], true);
        assert_eq!(result["requests"], json!([]));
        assert_eq!(result["data"][SIGN], picked["data"]);
    }
    let page = texts(&picked["steps"][0]["result"]["shown"]);
    for text in ["甲站", "丙站", "已签到", "登录成功"] {
        assert!(page.iter().any(|shown| shown == text), "{text}：{page:?}");
    }
    // “全部”它不认识：被当成已删除的站点去掉，一个站点都不签。退回之前要改成逐个选择。
    let all = scene(rollback, "选了全部");
    assert_eq!(all["config"]["sign_sites"], json!(["all"]));
    for step in all["steps"].as_array().unwrap() {
        assert_eq!(step["result"]["config"][SIGN]["sign_sites"], json!([]));
        assert_eq!(step["result"]["requests"], json!([]));
    }
}
