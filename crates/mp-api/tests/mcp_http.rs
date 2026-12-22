//! `/mcp` 与 `/mcp/tools`（工单 #95）：经过完整路由器、真实数据库与真实鉴权的端到端测试。
//!
//! 协议细节在 `mp-mcp` 用替身逐条对拍；这里回放契约中的 REST 用例与协议组，并验证进程内调用的身份收窄、确认、
//! 缓存头，以及受限密钥不能借批量请求、大小写、编码或其他工具绕过限制。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#[path = "../../mp-mcp/tests/support/compact.rs"]
mod compact;
#[path = "../../mp-db/tests/support/mod.rs"]
mod database;
#[path = "../../mp-downloader/tests/common/mod.rs"]
mod downloader_mock;
#[path = "../../mp-mediaserver/tests/common/mod.rs"]
mod mediaserver_mock;
#[path = "mcp_http/support.rs"]
mod support;
#[path = "mcp_http/tools.rs"]
mod tools;

use axum::http::StatusCode;
use compact::{compact, same};
use mp_auth::mcpkey::secret_digest;
use mp_config::PyValue;
use serde_json::{Value, json};
use support::{
    API_KEY, Access, Harness, check_cache_headers, contract, enabled, header, logs, raw_body,
    secret, text,
};

#[tokio::test]
async fn rest_and_protocol_match_python() {
    if !enabled() {
        return;
    }
    let harness = Harness::new("mcp_contract", &[]).await;
    let contract = contract();
    let mut checked = 0;
    for group in contract["rest"].as_array().unwrap() {
        let principal = text(&group["principal"]);
        for step in group["steps"].as_array().unwrap() {
            checked += 1;
            let request = &step["request"];
            let (method, path) = (text(&request["method"]), text(&request["path"]));
            let reply = harness
                .send(principal, method, path, raw_body(request))
                .await;
            let at = format!("{principal} {request}");
            let expected = &step["result"];
            assert_eq!(reply.status.as_u16(), expected["status"], "{at}");
            // 参数错误与未找到由框架直接回复，和 Python 一样没有缓存头。
            if reply.status.is_success() {
                check_cache_headers(&reply, &at);
            }
            let wanted = &expected["headers"];
            for name in [
                "x-total-count",
                "x-result-count",
                "x-page",
                "x-page-size",
                "allow",
                "www-authenticate",
            ] {
                assert_eq!(header(&reply.headers, name), wanted[name].as_str(), "{at}");
            }
            if reply.status == StatusCode::METHOD_NOT_ALLOWED {
                // 导出时没有装配应用的错误处理；完整结构见 `errors_on_the_endpoint_use_the_protocol_format`。
                assert_eq!(reply.body["error"]["message"], "Method Not Allowed", "{at}");
                continue;
            }
            let mut body = reply.body;
            if path.ends_with("/schema") && body["data"].is_object() {
                body["data"] = json!({"input_schema": body["data"].take()});
            }
            if body["error"]["code"] == -32700 {
                body["error"]["data"] = "<detail>".into();
            }
            let body = compact(body);
            assert!(
                same(&body, &expected["body"]),
                "{at}\n  实际 {body:.900}\n  期望 {:.900}",
                expected["body"]
            );
        }
    }
    let protocol = &contract["groups"][0];
    assert_eq!(protocol["name"], "protocol");
    for step in protocol["steps"].as_array().unwrap() {
        checked += 1;
        let request = &step["request"];
        let reply = harness
            .send("integration", "POST", "/mcp", raw_body(request))
            .await;
        let expected = &step["result"];
        assert_eq!(reply.status.as_u16(), expected["status"], "{request}");
        if reply.status.is_success() {
            check_cache_headers(&reply, "protocol");
        }
        let mut body = reply.body;
        if body["error"]["code"] == -32700 {
            body["error"]["data"] = "<detail>".into();
        }
        if let Some(info) = body.pointer_mut("/result/serverInfo") {
            assert_eq!(info["version"], mp_api::catalog::app_version());
            info["version"] = contract["version"].clone();
        }
        let body = compact(body);
        assert!(same(&body, &expected["body"]), "{request}\n  实际 {body}");
    }
    assert!(checked > 300);
}

#[tokio::test]
async fn credentials_and_origin() {
    if !enabled() {
        return;
    }
    let harness = Harness::new("mcp_access", &[]).await;
    let ping = json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}).to_string();
    let personal = format!("Bearer {}", secret("user_key"));
    let upper = format!("Bearer {}", secret("user_key").to_uppercase());
    let wrong = format!("Bearer {}", secret("user_key").replace('S', "T"));
    let global = format!("Bearer {API_KEY}");
    let evil = [
        ("x-api-key", API_KEY),
        ("host", "nas.local:3001"),
        ("origin", "https://evil.example.test"),
    ];
    let own = [
        ("x-api-key", API_KEY),
        ("host", "nas.local:3001"),
        ("origin", "http://nas.local:3001"),
    ];
    let cases: &[Access<'_>] = &[
        (&[], "", 401),
        (&[("x-api-key", API_KEY)], "", 200),
        (&[], "?apikey=contract-api-key-0123456789", 200),
        (&[("authorization", &personal)], "", 200),
        (&[("authorization", &upper)], "", 401),
        (&[("authorization", &wrong)], "", 401),
        (&[("authorization", &global)], "", 401),
        (&own, "", 200),
        (&evil, "", 403),
    ];
    for (headers, query, status) in cases {
        for (method, path) in [
            ("POST", "/mcp"),
            ("DELETE", "/mcp"),
            ("GET", "/mcp/tools"),
            ("GET", "/mcp/tools/moviepilot_api_read"),
            ("GET", "/mcp/tools/moviepilot_api_read/schema"),
            ("POST", "/mcp/tools/call"),
        ] {
            let body = match path {
                "/mcp" if method == "POST" => Some(ping.clone()),
                "/mcp/tools/call" => Some(json!({"tool_name": "missing"}).to_string()),
                _ => None,
            };
            let reply = harness
                .request(headers, method, &format!("{path}{query}"), body)
                .await;
            let at = format!("{headers:?} {method} {path}");
            let expected = if *status == 200 && method == "DELETE" {
                204
            } else {
                *status
            };
            assert_eq!(reply.status.as_u16(), expected, "{at}");
            if headers
                .first()
                .is_some_and(|(name, _)| *name == "authorization")
                && *status == 401
            {
                assert_eq!(header(&reply.headers, "www-authenticate"), Some("Bearer"));
            }
            if !headers.is_empty() {
                check_cache_headers(&reply, &at);
            }
        }
    }
    let query = format!("/mcp?apikey={}", secret("user_key"));
    let reply = harness.request(&[], "POST", &query, Some(ping)).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
}

/// 方法、请求头、状态码、错误码与提示。
type ErrorCase<'a> = (&'a str, &'a [(&'a str, &'a str)], u16, i64, &'a str);

/// `/mcp` 的错误是 JSON-RPC 格式，子路径仍是统一响应格式；期望值取自 Python 的真实应用。
#[tokio::test]
async fn errors_on_the_endpoint_use_the_protocol_format() {
    if !enabled() {
        return;
    }
    let harness = Harness::new("mcp_errors", &[]).await;
    let key = ("x-api-key", API_KEY);
    let evil = ("origin", "https://evil.example.test");
    let host = ("host", "nas.local:3001");
    let cases: &[ErrorCase<'_>] = &[
        ("POST", &[], 401, -32001, "apikey 校验不通过"),
        ("DELETE", &[], 401, -32001, "apikey 校验不通过"),
        (
            "POST",
            &[key, host, evil],
            403,
            -32001,
            "MCP 请求来源不受信任",
        ),
        ("GET", &[], 405, -32000, "Method Not Allowed"),
        ("PUT", &[key], 405, -32000, "Method Not Allowed"),
    ];
    for (method, headers, status, code, message) in cases {
        let reply = harness.request(headers, method, "/mcp", None).await;
        assert_eq!(reply.status.as_u16(), *status, "{method}");
        let expected = json!({"jsonrpc": "2.0", "id": null,
            "error": {"code": code, "message": message, "data": null}});
        assert_eq!(reply.body, expected, "{method}");
        if *status == 405 {
            assert!(header(&reply.headers, "allow").is_some());
        }
    }
    let reply = harness.request(&[], "GET", "/mcp/tools", None).await;
    let expected = json!({"success": false, "message": "apikey 校验不通过", "data": null});
    assert_eq!((reply.status.as_u16(), &reply.body), (401, &expected));
}

#[tokio::test]
async fn in_process_calls_use_the_narrowed_identity() {
    if !enabled() {
        return;
    }
    let harness = Harness::new("mcp_identity", &[]).await;
    harness
        .execute("UPDATE mcpapikey SET scopes = 'subscribe' WHERE name = 'admin_scoped'")
        .await;
    let subscriptions = json!({"operation_id": "subscription.list"});
    let names = |result: &Value| -> Vec<String> {
        assert_eq!(result["success"], true, "{result}");
        let items = result["data"].as_array().unwrap();
        items
            .iter()
            .map(|item| text(&item["username"]).to_owned())
            .collect()
    };
    // 管理员集成与不受限的管理员密钥看到全部；去掉管理员能力后只看到自己的。
    for (principal, count) in [
        ("integration", 3),
        ("admin_key", 3),
        ("admin_scoped", 1),
        ("admin_read_only", 1),
        ("user_key", 1),
        ("user_read_only", 1),
    ] {
        let result = harness.read(principal, subscriptions.clone()).await;
        let found = names(&result);
        assert_eq!(found.len(), count, "{principal} {found:?}");
        assert_eq!(result["collection"]["total_count"], count, "{principal}");
    }
    // 令牌载荷里的管理员标记同样收窄：下载历史按账号限定范围。
    let history = json!({"operation_id": "download.history.list"});
    harness
        .execute(
            "INSERT INTO downloadhistory (path, type, title, username) VALUES ('/a', '电影', '甲', '用户'), \
             ('/b', '电影', '乙', 'admin')",
        )
        .await;
    for (principal, count) in [("integration", 2), ("admin_scoped", 1), ("user_key", 1)] {
        let result = harness.read(principal, history.clone()).await;
        assert_eq!(
            result["data"].as_array().unwrap().len(),
            count,
            "{principal} {result}"
        );
    }
    // 账号实时降权立即生效：确认前后都按库里的权限判断。
    harness
        .execute("UPDATE \"user\" SET permissions = '{}' WHERE id = 2")
        .await;
    let refused = harness.read("user_key", subscriptions.clone()).await;
    assert_eq!(refused["success"], false);
    // 停用或重置身份后密钥本身失效。
    harness
        .execute("UPDATE \"user\" SET is_active = FALSE WHERE id = 2")
        .await;
    let reply = harness.send("user_key", "GET", "/mcp/tools", None).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn writes_need_a_single_use_confirmation() {
    if !enabled() {
        return;
    }
    let harness = Harness::new("mcp_confirm", &[]).await;
    let tool = "moviepilot_api_dangerous";
    let delete = |id: i64, token: Option<&str>| {
        let mut arguments =
            json!({"operation_id": "subscription.delete", "path_params": {"subscribe_id": id}});
        if let Some(token) = token {
            arguments["confirmation_token"] = token.into();
        }
        arguments
    };
    let asked = harness.call("admin_key", tool, delete(1, None)).await;
    assert_eq!(asked["error"], "confirmation_required", "{asked}");
    assert_eq!(harness.count("subscribe").await, 3);
    let token = text(&asked["confirmation_token"]).to_owned();
    // 换主体、换参数、改内容都不能用同一个令牌。
    for (principal, arguments) in [
        ("integration", delete(1, Some(&token))),
        ("admin_key", delete(2, Some(&token))),
        ("admin_key", delete(1, Some(&token.to_uppercase()))),
        ("admin_key", delete(1, Some(&format!("{token} ")))),
    ] {
        let refused = harness.call(principal, tool, arguments).await;
        assert_eq!(refused["success"], false, "{refused}");
    }
    assert_eq!(harness.count("subscribe").await, 3);
    let asked = harness.call("admin_key", tool, delete(1, None)).await;
    let token = text(&asked["confirmation_token"]).to_owned();
    // 同一个令牌并发使用，只执行一次。
    let attempts = (0..6).map(|_| harness.call("admin_key", tool, delete(1, Some(&token))));
    let results = futures_util::future::join_all(attempts).await;
    let done = results.iter().filter(|result| result["success"] == true);
    assert_eq!(done.count(), 1, "{results:?}");
    assert_eq!(harness.count("subscribe").await, 2);
    // `POST /mcp/tools/call` 走同一道确认。
    let body = json!({"tool_name": tool, "arguments": delete(2, None)}).to_string();
    let reply = harness
        .send("admin_key", "POST", "/mcp/tools/call", Some(body))
        .await;
    let result: Value = serde_json::from_str(text(&reply.body["data"]["result"])).unwrap();
    assert_eq!(result["error"], "confirmation_required");
    assert_eq!(harness.count("subscribe").await, 2);
}

/// 约束之外的调用：主体、工具与参数。
fn forbidden_calls() -> Vec<(&'static str, &'static str, Value)> {
    let delete = json!({"operation_id": "subscription.delete", "path_params": {"subscribe_id": 1}});
    let run = |id: &str| json!({"operation_id": id});
    let read = "moviepilot_api_read";
    let dangerous = "moviepilot_api_dangerous";
    vec![
        // 只读密钥：写与危险操作，换工具名、换级别都不行。
        (
            "admin_read_only",
            "moviepilot_api_write",
            run("subscription.search_all"),
        ),
        ("admin_read_only", dangerous, delete.clone()),
        ("admin_read_only", read, delete.clone()),
        (
            "admin_read_only",
            "Moviepilot_api_dangerous",
            delete.clone(),
        ),
        ("admin_read_only", "moviepilot_api_dangerous ", delete),
        // 管理员专用工具不对受限密钥开放。
        (
            "admin_read_only",
            "database_operation",
            json!({"action": "tables"}),
        ),
        (
            "admin_scoped",
            "downloader_operation",
            json!({"action": "instances.list"}),
        ),
        (
            "admin_operations",
            "mediaserver_operation",
            json!({"action": "instances.list"}),
        ),
        ("user_key", "send_message", json!({"message": "x"})),
        // 分类子集之外。
        ("admin_scoped", read, run("scheduler.list")),
        ("admin_scoped", read, run("subscription.list")),
        // 操作白名单之外；大小写、空白与通配变体不匹配。
        ("user_operations", read, run("subscription.list")),
        ("user_operations", read, run("SITE.LIST")),
        ("user_operations", read, run(" site.list")),
        ("user_operations", read, run("download.*")),
        (
            "user_operations",
            read,
            json!({"operation_id": ["site.list"]}),
        ),
        ("user_invalid_operations", read, run("site.list")),
        ("none_key", read, run("subscription.list")),
        // 普通用户调不到管理员操作。
        ("user_key", read, run("config.system.get")),
        (
            "user_key",
            dangerous,
            json!({"operation_id": "database.backups.delete", "path_params": {"name": "a"}}),
        ),
        // 暂未开放与不移植的操作。
        (
            "admin_key",
            read,
            json!({"operation_id": "plugin.config.get", "path_params": {"plugin_id": "x"}}),
        ),
        (
            "integration",
            dangerous,
            json!({"operation_id": "plugin.install", "path_params": {"plugin_id": "x"}}),
        ),
    ]
}

/// 受限密钥在发现与调用两处都看不到、也调不到约束之外的操作。
#[tokio::test]
async fn restricted_keys_cannot_get_around_their_limits() {
    if !enabled() {
        return;
    }
    let database = [("MCP_DATABASE_TOOL_ENABLE", PyValue::Bool(true))];
    let harness = Harness::new("mcp_restrict", &database).await;
    for (principal, tool, arguments) in forbidden_calls() {
        let result = harness.call(principal, tool, arguments.clone()).await;
        assert!(
            result["success"] != true && (result.is_string() || result.get("error").is_some()),
            "{principal} {tool} {arguments}：{result}"
        );
        // 与 Python 一样先要求确认再执行；确认之后仍由业务接口按账号权限拒绝。
        if let Some(token) = result.get("confirmation_token") {
            let mut confirmed = arguments.clone();
            confirmed["confirmation_token"] = token.clone();
            let result = harness.call(principal, tool, confirmed).await;
            assert_eq!(result["error"], "permission_denied", "{principal} {result}");
        }
    }
    assert_eq!(harness.count("subscribe").await, 3);
    // 发现：目录里没有约束之外的操作。
    let listed = |body: &Value| -> Vec<String> {
        let tools = body["result"]["tools"].as_array().unwrap();
        tools
            .iter()
            .filter_map(|tool| tool["inputSchema"]["properties"]["operation_id"]["enum"].as_array())
            .flatten()
            .map(|id| text(id).to_owned())
            .collect()
    };
    let body = harness
        .rpc("user_operations", "tools/list", json!({}))
        .await;
    let found = listed(&body);
    assert!(found.iter().all(|id| {
        id.starts_with("download.") || ["site.list", "subscription.add"].contains(&id.as_str())
    }));
    assert!(!found.is_empty());
    let body = harness
        .rpc("admin_read_only", "tools/list", json!({}))
        .await;
    let names: Vec<_> = body["result"]["tools"].as_array().unwrap().iter().collect();
    assert!(
        names
            .iter()
            .all(|tool| tool["name"] == "moviepilot_api_read"),
        "{names:?}"
    );
}

#[tokio::test]
async fn batches_and_duplicate_keys_do_not_bypass_checks() {
    if !enabled() {
        return;
    }
    let harness = Harness::new("mcp_batch", &[]).await;
    // 批量请求整体拒绝，不会执行其中任何一条。
    let one = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
        "name": "moviepilot_api_read", "arguments": {"operation_id": "site.list"}}});
    for body in [json!([one, one]), json!([[one]]), json!([])] {
        for principal in ["user_operations", "integration"] {
            let reply = harness
                .send(principal, "POST", "/mcp", Some(body.to_string()))
                .await;
            assert_eq!(reply.status, StatusCode::BAD_REQUEST);
            assert_eq!(reply.body["error"]["code"], -32600);
        }
    }
    // 重复的键以最后一个为准，检查与执行看到的是同一个值。
    let twice = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"moviepilot_api_read",
        "arguments":{"operation_id":"site.list","operation_id":"subscription.list"}}}"#;
    let reply = harness
        .send("user_operations", "POST", "/mcp", Some(twice.to_owned()))
        .await;
    let result = text(&reply.body["result"]["content"][0]["text"]);
    assert!(result.contains("\"success\": false"), "{result}");
}

/// 路径参数里的 `..`、`/`、`%2F`、`?` 都留在自己的参数里，不能改变所选的接口，也不能再次进入 `/mcp`。
#[tokio::test]
async fn path_parameters_cannot_change_the_route() {
    if !enabled() {
        return;
    }
    let harness = Harness::new("mcp_paths", &[]).await;
    let tool = "moviepilot_api_dangerous";
    let attempts = [
        "..",
        "../../..",
        "a/../../transfer/all",
        "%2E%2E",
        "..%2F..%2Fsubscribe%2F1",
        "x?_=1",
        "x#y",
        "../../../mcp/tools",
        "x\u{0}y",
        "x\r\ny",
    ];
    for name in attempts {
        let arguments =
            json!({"operation_id": "filter.custom.delete", "path_params": {"rule_id": name}});
        let asked = harness.call("integration", tool, arguments.clone()).await;
        let mut confirmed = arguments;
        confirmed["confirmation_token"] = asked["confirmation_token"].clone();
        let result = harness.call("integration", tool, confirmed).await;
        assert_ne!(result["success"], true, "{name:?} {result}");
        assert_eq!(harness.count("subscribe").await, 3, "{name:?}");

        let arguments = json!({"operation_id": "config.public.get", "path_params": {"key": name}});
        let result = harness.read("user_key", arguments).await;
        assert_ne!(result["success"], true, "{name:?} {result}");
        assert!(!result.to_string().contains("moviepilot_api_read"));
    }
    // 目录里没有任何操作指向 MCP 自己。
    assert!(
        mp_mcp::catalog::operations()
            .iter()
            .all(|operation| !operation.path.contains("/mcp"))
    );
}

#[tokio::test]
async fn secrets_and_arguments_stay_out_of_logs_and_results() {
    if !enabled() {
        return;
    }
    let harness = Harness::new("mcp_logs", &[]).await;
    let marker = "log-marker-7d1f";
    // 逐个绑定：测试自己的语句会进日志，不能带上要查找的内容。
    sqlx::query(
        "INSERT INTO site (name, domain, url, pri, public, is_active, cookie, apikey, token) VALUES \
         ('示例', 'example.org', 'https://example.org/', 1, 0, true, $1, $2, $3)",
    )
    .bind("uid=cookie-marker")
    .bind("apikey-marker")
    .bind("token-marker")
    .execute(&harness.pool)
    .await
    .unwrap();
    for principal in ["integration", "admin_key", "user_key", "user_operations"] {
        let sites = harness
            .read(principal, json!({"operation_id": "site.list"}))
            .await;
        let shown = sites.to_string();
        // 管理员能看到自己站点的 Cookie，与接口一致；其他主体看不到。
        let admin = ["integration", "admin_key"].contains(&principal);
        for secret in ["cookie-marker", "apikey-marker", "token-marker"] {
            assert_eq!(shown.contains(secret), admin, "{principal} {shown}");
        }
        let arguments =
            json!({"operation_id": "subscription.user.list", "path_params": {"username": marker}});
        harness.read(principal, arguments).await;
        harness
            .call(principal, marker, json!({"operation_id": marker}))
            .await;
    }
    let found = logs().0.lock().unwrap().clone();
    assert!(found.contains("MCP 个人密钥审计"), "应当有审计日志");
    for principal in contract()["principals"].as_object().unwrap().keys() {
        if principal != "integration" {
            assert!(!found.contains(&secret(principal)));
            assert!(!found.contains(&secret_digest(&secret(principal))));
        }
    }
    for hidden in [
        API_KEY,
        "Bearer ey",
        "e-marker",
        "y-marker",
        "n-marker",
        "mpc1.",
    ] {
        let line = found.lines().find(|line| line.contains(hidden));
        assert_eq!(line, None, "日志里不应当有 {hidden}");
    }
    // 审计日志只有身份、工具与操作；调用方给出的文本不会写进去。
    let audits = found
        .lines()
        .filter(|line| line.contains("MCP 个人密钥审计"));
    for line in audits {
        assert!(!line.contains(marker), "{line}");
    }
}

/// 来源写在路径里的操作与后来补上接口的操作，都能走到处理函数。
#[tokio::test]
async fn operations_added_later_reach_their_routes() {
    if !enabled() {
        return;
    }
    let harness = Harness::new("mcp_routes", &[]).await;
    let calls = [
        json!({"operation_id": "media.person.credits", "path_params": {"source": "tmdb", "person_id": 1}}),
        json!({"operation_id": "media.person.credits", "path_params": {"source": "douban", "person_id": 1}}),
        json!({"operation_id": "media.cache.get"}),
        json!({"operation_id": "system.network.targets"}),
    ];
    for arguments in calls {
        let result = harness.read("integration", arguments.clone()).await;
        assert_ne!(result["status_code"], 404, "{arguments} {result}");
    }
}
