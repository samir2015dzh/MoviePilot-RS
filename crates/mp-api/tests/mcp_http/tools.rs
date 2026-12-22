//! 业务网关以外的工具经过真实装配：下载器、媒体服务器、数据库、消息、资料与只读资源。

use std::sync::Arc;

use mp_api::recognize::ParseConfig;
use mp_config::PyValue;
use mp_download::DownloaderRuntime;
use mp_downloader::qbittorrent;
use mp_library::MediaServerRuntime;
use mp_mediaserver::emby;
use serde_json::{Value, json};
use sqlx::Row as _;

use crate::support::{Harness, enabled, logs, text};
use crate::{downloader_mock, mediaserver_mock};

/// 服务动作契约里的一个成功用例。
fn case(part: &str, action: &str) -> Value {
    let contract = include_str!("../../../../contracts/mcp/services.json");
    let contract: Value = serde_json::from_str(contract).unwrap();
    let cases = contract[part].as_array().unwrap();
    let found = cases.iter().find(|case| {
        case["action"] == action
            && case["result"]["success"] == true
            && case["configs"].as_array().is_some_and(|c| c.len() == 1)
    });
    found.unwrap_or_else(|| panic!("没有 {action}")).clone()
}

async fn set_config(harness: &Harness, key: &str, value: &Value) {
    sqlx::query("INSERT INTO systemconfig (key, value) VALUES ($1, CAST($2 AS json))")
        .bind(key)
        .bind(value.to_string())
        .execute(&harness.pool)
        .await
        .unwrap();
}

async fn call_confirmed(harness: &Harness, tool: &str, arguments: &Value) -> Value {
    let asked = harness.call("integration", tool, arguments.clone()).await;
    assert_eq!(asked["error"], "confirmation_required", "{asked}");
    assert_eq!(asked["execution_outcome"], "not_executed");
    let mut confirmed = arguments.clone();
    confirmed["confirmation_token"] = asked["confirmation_token"].clone();
    harness.call("integration", tool, confirmed).await
}

#[tokio::test]
async fn downloader_uses_the_running_instance() {
    if !enabled() {
        return;
    }
    let harness = Harness::new("mcp_downloader", &[]).await;
    let tool = "downloader_operation";
    let list = json!({"action": "instances.list", "arguments": {}});
    let result = harness.call("integration", tool, list.clone()).await;
    assert_eq!(result["data"], json!([]), "{result}");

    let case = case("downloader", "tasks.list");
    let exchanges = case["exchanges"].as_array().unwrap();
    let server = downloader_mock::MockServer::start(exchanges).await;
    let configs = server.substitute(&case["configs"]);
    set_config(&harness, "Downloaders", &configs).await;
    let options = {
        let settings = harness.service.settings();
        ParseConfig::default().parse_options(&settings)
    };
    let deps = qbittorrent::ClientDeps {
        sleeper: Arc::new(downloader_mock::RecordingSleeper::default()),
        trust_env: false,
    };
    let tag = Arc::new(|| "MOVIEPILOT".to_owned());
    let runtime = DownloaderRuntime::assemble(configs.clone(), tag, options, deps).await;
    harness.state.set_downloader(runtime);

    let arguments = json!({"client": configs[0]["name"], "action": case["action"],
        "arguments": case["arguments"]});
    let result = harness.call("admin_key", tool, arguments).await;
    assert_eq!(server.normalize(&result), case["result"]);
    server.assert_requests("tasks.list", exchanges);
    // 实例列表只有名称与类型，没有地址和口令。
    let result = harness.call("integration", tool, list).await;
    assert_eq!(result["data"][0]["name"], configs[0]["name"]);
    let shown = result.to_string();
    for (key, value) in configs[0]["config"].as_object().unwrap() {
        if let Some(value) = value.as_str().filter(|value| value.len() > 3) {
            assert!(!shown.contains(value), "{key} 出现在实例列表里");
        }
    }
    // 删除任务先要求确认，确认前没有发出请求。
    let delete = json!({"action": "tasks.delete", "arguments": {"task_id": "a"}});
    let asked = harness.call("integration", tool, delete).await;
    assert_eq!(asked["error"], "confirmation_required", "{asked}");
    // 其他主体看不到这个工具。
    for principal in ["user_key", "admin_read_only", "admin_scoped"] {
        let arguments = json!({"action": "instances.list"});
        let refused = harness.call(principal, tool, arguments).await;
        assert!(!refused.to_string().contains("provider"), "{refused}");
    }
}

#[tokio::test]
async fn mediaserver_uses_the_running_instance() {
    if !enabled() {
        return;
    }
    let harness = Harness::new("mcp_mediaserver", &[]).await;
    let case = case("mediaserver", "playback.sessions");
    let exchanges = case["exchanges"].as_array().unwrap();
    let server = mediaserver_mock::MockServer::start(exchanges).await;
    let configs = server.substitute(&case["configs"]);
    set_config(&harness, "MediaServers", &configs).await;
    let deps = emby::ClientDeps { trust_env: false };
    let superuser = Arc::new(|| Some("admin".to_owned()));
    let runtime = MediaServerRuntime::assemble(configs.clone(), superuser, deps).await;
    harness.state.set_mediaserver(runtime);
    let arguments = json!({"server": configs[0]["name"], "action": case["action"],
        "arguments": case["arguments"]});
    let result = harness
        .call("integration", "mediaserver_operation", arguments)
        .await;
    assert_eq!(server.normalize(&result), case["result"]);
    server.assert_requests("playback.sessions", exchanges);
}

/// 配置里有、但没能启动的实例回固定说明，不带连接信息。
#[tokio::test]
async fn unavailable_instances_do_not_reveal_connections() {
    if !enabled() {
        return;
    }
    let harness = Harness::new("mcp_inactive", &[]).await;
    let options = ParseConfig::default().parse_options(&harness.service.settings());
    let runtime = DownloaderRuntime::assemble(
        Value::Null,
        Arc::new(String::new),
        options,
        qbittorrent::ClientDeps::default(),
    );
    harness.state.set_downloader(runtime.await);
    let downloaders = json!([{"name": "主", "type": "qbittorrent", "enabled": true, "default": true,
        "config": {"host": "http://nas.invalid:8080", "username": "u-marker", "password": "p-marker"}}]);
    set_config(&harness, "Downloaders", &downloaders).await;
    let arguments = json!({"action": "tasks.list", "arguments": {}});
    let result = harness
        .call("integration", "downloader_operation", arguments)
        .await;
    assert_eq!(result["success"], false, "{result}");
    assert_eq!(result["message"], "下载器连接不可用");
    let shown = result.to_string();
    assert!(!shown.contains("marker") && !shown.contains("nas.invalid"));
}

#[tokio::test]
async fn database_tool_is_hidden_until_enabled() {
    if !enabled() {
        return;
    }
    let tool = "database_operation";
    let tables = json!({"action": "tables", "arguments": {}});
    let harness = Harness::new("mcp_db_off", &[]).await;
    let listed = harness.rpc("integration", "tools/list", json!({})).await;
    assert!(!listed.to_string().contains(tool));
    let refused = harness.call("integration", tool, tables.clone()).await;
    assert!(!refused.to_string().contains("subscribe"), "{refused}");

    let enabled = [("MCP_DATABASE_TOOL_ENABLE", PyValue::Bool(true))];
    let harness = Harness::new("mcp_db_on", &enabled).await;
    let result = harness.call("admin_key", tool, tables.clone()).await;
    assert!(result.to_string().contains("subscribe"), "{result}");
    for principal in ["user_key", "admin_read_only", "admin_scoped"] {
        let refused = harness.call(principal, tool, tables.clone()).await;
        assert!(!refused.to_string().contains("subscribe"), "{refused}");
    }

    // 查询在只读会话里执行；写入、带 `write` 的查询与读取凭据表都要确认。
    let query =
        json!({"action": "query", "arguments": {"sql": "SELECT count(*) AS n FROM subscribe"}});
    let result = harness.call("integration", tool, query).await;
    assert!(result.to_string().contains('3'), "{result}");
    let sneaky = "WITH gone AS (DELETE FROM subscribe RETURNING id) SELECT * FROM gone";
    let query = json!({"action": "query", "arguments": {"sql": sneaky}});
    harness.call("integration", tool, query).await;
    assert_eq!(harness.count("subscribe").await, 3);
    let sql = "UPDATE subscribe SET state = 'S' WHERE id = 1";
    call_confirmed(
        &harness,
        tool,
        &json!({"action": "write", "arguments": {"sql": sql}}),
    )
    .await;
    let sql = "UPDATE subscribe SET state = 'S' WHERE id = 2";
    call_confirmed(
        &harness,
        tool,
        &json!({"action": "query", "arguments": {"sql": sql, "write": true}}),
    )
    .await;
    let row = sqlx::query("SELECT count(*) FROM subscribe WHERE state = 'S'")
        .fetch_one(&harness.pool)
        .await
        .unwrap();
    assert_eq!(row.get::<i64, _>(0), 2);
    set_config(&harness, "Marker", &json!("db-secret-marker")).await;
    let sql = "SELECT value FROM systemconfig WHERE key = 'Marker'";
    let hidden = json!({"action": "query", "arguments": {"sql": sql}});
    let refused = harness.call("integration", tool, hidden).await;
    assert!(!refused.to_string().contains("db-secret-marker"));
    let shown = json!({"action": "query", "arguments": {"sql": sql, "show_secrets": true}});
    let result = call_confirmed(&harness, tool, &shown).await;
    assert!(result.to_string().contains("db-secret-marker"), "{result}");
    // 语句与结果都可能含凭据，不进任何级别的日志。
    let sql = "SELECT 'sql-text-marker' AS value";
    let query = json!({"action": "query", "arguments": {"sql": sql}});
    let result = harness.call("integration", tool, query).await;
    assert!(result.to_string().contains("sql-text-marker"), "{result}");
    let logs = logs().0.lock().unwrap().clone();
    for hidden in ["db-secret-marker", "sql-text-marker"] {
        let line = logs.lines().find(|line| line.contains(hidden));
        assert_eq!(line, None, "日志里不应当有 {hidden}");
    }
}

/// 消息走消息服务：未就绪时说明原因；就绪后按通知类型路由，不写历史。
#[tokio::test]
async fn messages_go_through_the_message_service() {
    if !enabled() {
        return;
    }
    let harness = Harness::new("mcp_message", &[]).await;
    let arguments = json!({"title": "标题", "message": "message-marker"});
    let tool = "send_message";
    let result = harness.call("integration", tool, arguments.clone()).await;
    assert_eq!(result["execution_outcome"], "failed", "{result}");

    let clock = Arc::new(mp_runtime::clock::SystemClock);
    let messages = mp_api::messaging::compose(&harness.state, &harness.service, None, clock)
        .await
        .unwrap_or_else(|error| panic!("{}", error.message));
    messages.start().await.unwrap();
    harness.state.set_messages(&harness.service, messages);
    let result = harness.call("integration", tool, arguments.clone()).await;
    assert_eq!(result, "消息已发送");
    assert_eq!(harness.count("message").await, 0);
    let refused = harness.call("user_key", tool, arguments).await;
    assert_ne!(refused, "消息已发送");
}

/// 只读资源对任何有效密钥都一样；读不到服务器文件。
#[tokio::test]
async fn resources_are_read_only_documents() {
    if !enabled() {
        return;
    }
    let harness = Harness::new("mcp_resources", &[]).await;
    let all = harness
        .rpc("integration", "resources/list", json!({}))
        .await;
    let listed = all["result"]["resources"].as_array().unwrap();
    assert!(!listed.is_empty());
    for principal in ["user_key", "none_key", "admin_read_only"] {
        let own = harness.rpc(principal, "resources/list", json!({})).await;
        assert_eq!(own["result"], all["result"], "{principal}");
    }
    let uri = "moviepilot://skills/moviepilot-api/SKILL.md";
    let found = harness
        .rpc("user_key", "resources/read", json!({"uri": uri}))
        .await;
    let content = &found["result"]["contents"][0];
    assert_eq!(
        (&content["uri"], &content["mimeType"]),
        (&uri.into(), &"text/markdown".into())
    );
    assert!(text(&content["text"]).starts_with("---\nname: moviepilot-api\n"));
    for uri in [
        "moviepilot://docs/../../../etc/passwd",
        "moviepilot://skills/..%2F..%2FCargo.toml",
        "moviepilot://config/app.env",
        "file:///etc/passwd",
        "/etc/passwd",
    ] {
        let refused = harness
            .rpc("integration", "resources/read", json!({"uri": uri}))
            .await;
        assert_eq!(refused["error"]["code"], -32002, "{uri}");
    }
}
