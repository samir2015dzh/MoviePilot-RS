//! 外部智能体的完整流程：创建个人密钥 → 发现工具 → 确认后新增订阅 → 搜索下载 → 查看下载器 → 吊销密钥。

use super::*;

/// 用个人密钥调用一个工具，返回工具给出的 JSON。
async fn call(app: &App, key: &str, tool: &str, arguments: &Value) -> Value {
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": tool, "arguments": arguments}});
    let reply = app.http("POST", "/mcp", key, &body.to_string()).await;
    let text = reply["result"]["content"][0]["text"].as_str().unwrap();
    serde_json::from_str(text).unwrap_or_else(|_| panic!("{tool}：{text}"))
}

/// 第一次调用要求确认且不执行，带上令牌重试才执行。
async fn confirmed(app: &App, key: &str, tool: &str, mut arguments: Value) -> Value {
    let asked = call(app, key, tool, &arguments).await;
    assert_eq!(asked["error"], "confirmation_required", "{asked}");
    arguments["confirmation_token"] = asked["confirmation_token"].clone();
    call(app, key, tool, &arguments).await
}

async fn agent_flow() {
    let world = World::new("acceptance_mcp").await;
    let app = world.boot(start()).await;
    let token = app.admin().await;
    let created = json!({"name": "agent"}).to_string();
    let created = app.http("POST", "/mcp/keys", &token, &created).await;
    let key = created["data"]["secret"].as_str().unwrap().to_owned();
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}).to_string();
    let listed = app.http("POST", "/mcp", &key, &body).await;
    let tools = listed["result"]["tools"].as_array().unwrap();
    assert!(
        tools
            .iter()
            .any(|tool| tool["name"] == "moviepilot_api_read")
    );

    let write = "moviepilot_api_write";
    let subscription = json!({"operation_id": "subscription.add", "body": {
        "name": TITLE, "type": "电视剧", "year": YEAR, "media_source": "themoviedb",
        "media_id": "202", "season": 1,
    }});
    let added = confirmed(&app, &key, write, subscription).await;
    assert_eq!(added["success"], true, "{added}");
    assert_eq!(app.count("subscribe").await, 1);
    let id = added["data"]["id"].as_i64().unwrap();

    world.stand.publish(FIRST);
    app.advance(61);
    let search =
        json!({"operation_id": "subscription.search", "path_params": {"subscribe_id": id}});
    let started = confirmed(&app, &key, write, search).await;
    assert_eq!(started["success"], true, "{started}");
    app.search().await;
    assert_eq!(world.stand.added(), [FIRST]);

    let tasks = json!({"action": "tasks.list", "arguments": {}});
    let tasks = call(&app, &key, "downloader_operation", &tasks).await;
    assert_eq!(tasks["success"], true, "{tasks}");
    assert!(tasks.to_string().contains(FIRST), "{tasks}");
    let sites = json!({"operation_id": "subscription.list"});
    let shown = call(&app, &key, "moviepilot_api_read", &sites).await;
    assert_eq!(shown["collection"]["total_count"], 1, "{shown}");
    for text in [tasks.to_string(), shown.to_string()] {
        assert!(!text.contains(PASSKEY) && !text.contains("cookie-000000"));
    }

    // 吊销后立即失效。
    let id = created["data"]["key_id"].as_str().unwrap();
    app.http("DELETE", &format!("/mcp/keys/{id}"), &token, "")
        .await;
    let request = format!(
        "POST /api/v1/mcp HTTP/1.0\r\nHost: localhost\r\nAuthorization: Bearer {key}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", app.port))
        .await
        .unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut reply = String::new();
    stream.read_to_string(&mut reply).await.unwrap();
    assert!(reply.contains(" 401 "), "{reply}");
    app.stop().await;
}

#[test]
fn an_agent_subscribes_and_downloads() {
    accept(agent_flow());
}
