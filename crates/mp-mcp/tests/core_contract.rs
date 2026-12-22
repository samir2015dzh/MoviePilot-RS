//! 与 `contracts/mcp/core.json` 对拍：权限矩阵、参数合同、分级与紧凑合同、确认令牌、脱敏、结果状态与截断。

use mp_authorization::authorize_web_operation;
use mp_mcp::catalog::{self, Tier};
use mp_mcp::confirm::ConfirmationGate;
use mp_mcp::{arguments, projection, py, result, sanitize, schema};
use ring::digest;
use serde_json::Value;

fn contract() -> Value {
    serde_json::from_str(include_str!("../../../contracts/mcp/core.json")).unwrap()
}

fn list(value: &Value) -> &Vec<Value> {
    value.as_array().unwrap()
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap()
}

fn sha256(value: &Value) -> String {
    let digest = digest::digest(&digest::SHA256, py::dumps(value).as_bytes());
    mp_auth::lax::hex(digest.as_ref())
}

/// 收集不一致的条目，一次报告前几条。
#[derive(Default)]
struct Mismatches(Vec<String>);

impl Mismatches {
    fn check(&mut self, label: impl std::fmt::Debug, actual: &Value, expected: &Value) {
        // 键顺序也是合同的一部分。
        let (actual, expected) = (py::dumps(actual), py::dumps(expected));
        if actual != expected {
            self.0.push(format!(
                "{label:?}\n  实际 {actual:.600}\n  期望 {expected:.600}"
            ));
        }
    }
}

impl Drop for Mismatches {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            let shown = self.0.iter().take(8).cloned().collect::<Vec<_>>();
            assert!(
                self.0.is_empty(),
                "{} 条不一致：\n{}",
                self.0.len(),
                shown.join("\n")
            );
        }
    }
}

#[test]
fn web_permissions() {
    let contract = contract();
    let sets = contract["web"]["permissions"].as_object().unwrap();
    let mut found = Mismatches::default();
    for row in list(&contract["web"]["rows"]) {
        let id = text(&row["operation_id"]);
        let mut allowed = Vec::new();
        let mut reasons = Vec::new();
        for (name, permissions) in sets {
            match authorize_web_operation(false, Some(permissions), id, row["media_type"].as_str())
            {
                Ok(()) => allowed.push(name.clone()),
                Err(reason) => reasons.push(reason),
            }
        }
        reasons.sort();
        reasons.dedup();
        found.check((id, "allowed"), &allowed.into(), &row["allowed"]);
        found.check((id, "reasons"), &reasons.into(), &row["reasons"]);
        assert!(authorize_web_operation(true, None, id, None).is_ok());
    }
}

#[test]
fn canonical_arguments() {
    let contract = contract();
    let mut found = Mismatches::default();
    for group in ["cases", "generated"] {
        for case in list(&contract["arguments"][group]) {
            let arguments = case["arguments"].as_object().unwrap();
            // Python 会按字段声明重排，JSON 里字段顺序不影响含义，只比较内容。
            let (actual, expected) = match arguments::canonical(arguments) {
                Ok(value) => (Value::Object(value), &case["result"]),
                Err(error) => (Value::from(error.to_string()), &case["error"]),
            };
            if !py::equal(&actual, expected) {
                found.check(&case["arguments"], &actual, expected);
            }
        }
    }
}

#[test]
fn input_contracts() {
    let contract = contract();
    let mut found = Mismatches::default();
    for (id, expected) in contract["arguments"]["contracts"].as_object().unwrap() {
        found.check(id, &arguments::input_contract(id), expected);
    }
    let hashes = contract["arguments"]["contract_sha256"]
        .as_object()
        .unwrap();
    assert_eq!(hashes.len(), catalog::operations().len() + 1);
    for (id, expected) in hashes {
        found.check(id, &sha256(&arguments::input_contract(id)).into(), expected);
    }
}

#[test]
fn tier_schemas_and_projection() {
    let contract = contract();
    let mut found = Mismatches::default();
    for tier in Tier::ALL {
        let expected = &contract["schemas"]["tiers"][tier.as_str()];
        let schema = schema::for_tier(tier, |_| true).unwrap();
        found.check(
            tier,
            &schema["properties"]["operation_id"]["enum"],
            &expected["operations"],
        );
        found.check(tier, &sha256(&schema).into(), &expected["sha256"]);
        found.check(
            tier,
            &projection::project(&schema).unwrap(),
            &expected["compact"],
        );
    }
    for case in list(&contract["schemas"]["projection"]) {
        let schema = &case["schema"];
        let projected = projection::project(schema).unwrap_or_else(|| schema.clone());
        found.check(&schema["title"], &projected, &case["result"]);
    }
}

#[test]
fn confirmation_tokens() {
    let contract = contract();
    let section = &contract["confirmation"];
    let secret: Vec<u8> = (0..32).collect();
    assert_eq!(mp_auth::lax::hex(&secret), text(&section["secret"]));
    let now = section["now"].as_f64().unwrap();
    for case in list(&section["tokens"]) {
        let gate = ConfirmationGate::new(&secret, Box::new(move || now));
        let (principal, tool) = (text(&case["principal"]), text(&case["tool"]));
        let arguments = case["arguments"].as_object().unwrap();
        let token = gate.issue_with(principal, tool, arguments, text(&case["nonce"]));
        assert_eq!(token, text(&case["token"]));
        assert!(gate.consume(&token, principal, tool, arguments));
        assert!(
            !gate.consume(&token, principal, tool, arguments),
            "只能用一次"
        );
    }
}

#[test]
fn sanitizing() {
    let contract = contract();
    let section = &contract["sanitizer"];
    let mut found = Mismatches::default();
    for case in list(&section["values"]) {
        let value = &case["value"];
        found.check(value, &sanitize::sanitize(value), &case["result"]);
    }
    for case in list(&section["texts"]) {
        let value = &case["text"];
        found.check(value, &sanitize::sanitize(value), &case["result"]);
    }
    for case in list(&section["placeholders"]) {
        let value = &case["value"];
        let actual = sanitize::contains_redacted(value).into();
        found.check(value, &actual, &case["result"]);
    }
    for case in list(&section["summaries"]) {
        let size = usize::try_from(case["max_chars"].as_u64().unwrap()).unwrap();
        let actual = sanitize::summarize(&case["value"], size).into();
        found.check(&case["value"], &actual, &case["result"]);
    }
    for case in list(&section["errors"]) {
        let message = text(&case["message"]);
        let actual = sanitize::summarize_error("ValueError", message).into();
        found.check(message, &actual, &case["result"]);
    }
}

#[test]
fn outcomes_and_limits() {
    let contract = contract();
    let mut found = Mismatches::default();
    for case in list(&contract["results"]["outcomes"]) {
        let actual = result::inspect(text(&case["text"])).as_str().into();
        found.check(&case["text"], &actual, &case["outcome"]);
    }
    for case in list(&contract["results"]["limits"]) {
        let size = usize::try_from(case["max_chars"].as_u64().unwrap()).unwrap();
        let actual = result::limit(text(&case["text"]).to_owned(), "工具", size).into();
        found.check(&case["text"], &actual, &case["result"]);
    }
}
