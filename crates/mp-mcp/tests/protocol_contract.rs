//! 与 `contracts/mcp/protocol.json` 对拍 `POST /mcp`：协议、发现、确认、权限、业务网关与服务、消息、资料工具的分派。
//!
//! 宿主能力是替身，按用例返回固定响应并记录请求；一组用例共用一个 [`Server`]，确认令牌与资料引用沿用之前返回的值。

mod support;

use std::sync::Arc;

use mp_mcp::Server;
use mp_mcp::catalog;
use mp_mcp::principal::{KeyPrincipal, Principal};
use regex::Regex;
use serde_json::{Value, json};
use support::{Audit, FakeHost, compact, user};

fn contract() -> Value {
    serde_json::from_str(include_str!("../../../contracts/mcp/protocol.json")).unwrap()
}

fn principal(contract: &Value, name: &str) -> Principal {
    let given = &contract["principals"][name];
    if given.is_null() {
        return Principal::Admin;
    }
    let list = |key: &str| serde_json::from_value(given[key].clone()).unwrap();
    Principal::Key(Box::new(KeyPrincipal {
        user: user(&contract["users"][given["user"].as_str().unwrap()]),
        key_id: given["key_id"].as_str().unwrap().to_owned(),
        read_only: given["read_only"].as_bool().unwrap(),
        scopes: list("scopes"),
        operations: list("operations"),
    }))
}

/// 之前返回的令牌与引用。
#[derive(Default)]
struct Returned {
    tokens: Vec<String>,
    references: Vec<String>,
}

impl Returned {
    /// 换掉请求里的占位符：`{token}`、`{token:-1}`、`{ref:1}`。
    fn fill(&self, request: &str) -> String {
        let token = Regex::new(r"\{token(?::(-?\d+))?\}").unwrap();
        let reference = Regex::new(r"\{ref:(\d+)\}").unwrap();
        let text = token.replace_all(request, |found: &regex::Captures<'_>| {
            let back: usize = found
                .get(1)
                .map_or(0, |back| back.as_str()[1..].parse().unwrap());
            let count = self.tokens.len();
            if count == 0 {
                "无".to_owned()
            } else {
                self.tokens[count - 1 - back].clone()
            }
        });
        let pick = |found: &regex::Captures<'_>| {
            let number: usize = found[1].parse().unwrap();
            self.references[number - 1].clone()
        };
        reference.replace_all(&text, pick).into_owned()
    }

    /// 记下新返回的值并换成占位符。
    fn hide(&mut self, response: &str) -> String {
        let token = Regex::new(r"mpc1\.\d+\.[\w-]+\.[0-9a-f]{64}").unwrap();
        let found = token.find_iter(response).map(|found| found.as_str());
        self.tokens.extend(found.map(str::to_owned));
        let mut text = token.replace_all(response, "<token>").into_owned();
        for found in Regex::new(r"ref_[0-9a-f]{32}").unwrap().find_iter(response) {
            let found = found.as_str().to_owned();
            if !self.references.contains(&found) {
                self.references.push(found);
            }
        }
        for (index, reference) in self.references.iter().enumerate() {
            text = text.replace(reference, &format!("<ref:{}>", index + 1));
        }
        text
    }
}

/// 有意差异：审计日志只写目录里的工具与操作标识，误填的内容不进日志；Python 原样写入。
fn audited(lines: &Value) -> Value {
    let pattern = Regex::new(r"tool=(.*), operation_id=(.*), read_only=").unwrap();
    let Some(lines) = lines.as_array() else {
        return Value::Null;
    };
    let known = |line: &Value| -> Value {
        let line = line.as_str().unwrap();
        let replace = |found: &regex::Captures<'_>| {
            let tool = catalog::tools().iter().any(|tool| tool.name == found[1]);
            let operation = &found[2] == "-" || catalog::find(&found[2]).is_some();
            format!(
                "tool={}, operation_id={}, read_only=",
                if tool { &found[1] } else { "(未知工具)" },
                if operation {
                    &found[2]
                } else {
                    "(未知操作)"
                },
            )
        };
        pattern.replace(line, replace).into_owned().into()
    };
    lines.iter().map(known).collect()
}

#[tokio::test]
async fn json_rpc() {
    let contract = contract();
    let audit = Audit::install();
    let mut failures = Vec::new();
    let mut checked = 0;
    for group in contract["groups"].as_array().unwrap() {
        let name = group["name"].as_str().unwrap();
        let principal = principal(&contract, group["principal"].as_str().unwrap());
        let server = Server::default();
        let host = Arc::new(FakeHost::new(&contract, &group["settings"]));
        let mut returned = Returned::default();
        for step in group["steps"].as_array().unwrap() {
            checked += 1;
            let request = &step["request"];
            let filled: Value = serde_json::from_str(&returned.fill(&request.to_string())).unwrap();
            host.start(&filled);
            audit.take();
            let body = match filled.get("raw") {
                Some(raw) => {
                    serde_json::from_str(raw.as_str().unwrap()).map_err(|error| error.to_string())
                }
                None => Ok(filled["body"].clone()),
            };
            let schema_mode = request["schema_mode"].as_str();
            let shared: Arc<dyn mp_mcp::host::Host> = Arc::clone(&host) as _;
            let reply = server.rpc(shared, &principal, schema_mode, body).await;
            let mut body = reply.body.unwrap_or_default();
            if body["error"]["code"] == -32700 {
                body["error"]["data"] = "<detail>".into();
            }
            // 有意差异：数据库工具说明里的凭据表名单，见 `catalog::REWORDED`；换回原句再比较。
            let mut body = body.to_string();
            for (from, to) in catalog::REWORDED {
                body = body.replace(to, from);
            }
            let hidden = returned.hide(&body);
            let mut actual = json!({
                "result": {"status": reply.status, "body": compact(serde_json::from_str(&hidden).unwrap())},
            });
            let calls = host.take_calls();
            if !calls.is_empty() {
                actual["calls"] = calls.into();
            }
            let logged = audit.take();
            if !logged.is_empty() {
                actual["audit"] = logged.into();
            }
            let mut expected = step.clone();
            expected["audit"] = audited(&step["audit"]);
            for part in ["result", "calls", "audit"] {
                let (actual, expected) = (&actual[part], &expected[part]);
                if !support::same(actual, expected) {
                    failures.push(format!(
                        "{name} {part} {}\n  实际 {:.900}\n  期望 {:.900}",
                        &format!("{:.300}", request.to_string()),
                        actual.to_string(),
                        expected.to_string()
                    ));
                }
            }
        }
    }
    assert!(checked > 700);
    let shown = failures.iter().take(12).cloned().collect::<Vec<_>>();
    assert!(
        failures.is_empty(),
        "{} 处不一致：\n{}",
        failures.len(),
        shown.join("\n")
    );
}
