//! 确认令牌的反例：重放、过期、换主体、换工具、换参数、篡改与伪造。

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use mp_mcp::confirm::{ConfirmationGate, TTL_SECONDS};
use serde_json::{Map, Value, json};

const TOOL: &str = "moviepilot_api_write";
const PRINCIPAL: &str = "user_key:1";

fn arguments(job: &str) -> Map<String, Value> {
    json!({"operation_id": "scheduler.run", "query": {"jobid": job}})
        .as_object()
        .unwrap()
        .clone()
}

fn gate() -> (ConfirmationGate, Arc<AtomicI64>) {
    let now = Arc::new(AtomicI64::new(1_800_000_000));
    let clock = Arc::clone(&now);
    #[expect(clippy::cast_precision_loss, reason = "测试用的小整数时间")]
    let clock = Box::new(move || clock.load(Ordering::Relaxed) as f64);
    (ConfirmationGate::new(b"contract-secret", clock), now)
}

#[test]
fn bound_to_principal_tool_and_arguments() {
    let (gate, _) = gate();
    let given = arguments("a");
    let token = gate.issue(PRINCIPAL, TOOL, &given);
    assert!(!gate.consume(&token, "user_key:2", TOOL, &given));
    assert!(!gate.consume(&token, "admin_integration", TOOL, &given));
    assert!(!gate.consume(&token, PRINCIPAL, "moviepilot_api_dangerous", &given));
    assert!(!gate.consume(&token, PRINCIPAL, TOOL, &arguments("b")));
    let mut extended = given.clone();
    extended.insert("body".into(), Value::Null);
    assert!(!gate.consume(&token, PRINCIPAL, TOOL, &extended));
    // 主体与工具之间的边界不能靠换行挪动。
    assert!(!gate.consume(&token, "user_key", &format!("1\n{TOOL}"), &given));
    // 上面的失败都不消耗令牌；字段顺序不影响指纹。
    let reordered = json!({"query": {"jobid": "a"}, "operation_id": "scheduler.run"});
    assert!(gate.consume(&token, PRINCIPAL, TOOL, reordered.as_object().unwrap()));
}

#[test]
fn single_use_even_after_many_tokens() {
    let (gate, _) = gate();
    let given = arguments("a");
    let first = gate.issue(PRINCIPAL, TOOL, &given);
    assert!(gate.consume(&first, PRINCIPAL, TOOL, &given));
    // Python 版核销超过 4096 条后会忘记最早的记录。
    for _ in 0..4200 {
        let token = gate.issue(PRINCIPAL, TOOL, &given);
        assert!(gate.consume(&token, PRINCIPAL, TOOL, &given));
    }
    assert!(!gate.consume(&first, PRINCIPAL, TOOL, &given));
}

#[test]
fn expires() {
    let (gate, now) = gate();
    let given = arguments("a");
    let token = gate.issue(PRINCIPAL, TOOL, &given);
    now.fetch_add(TTL_SECONDS + 1, Ordering::Relaxed);
    assert!(!gate.consume(&token, PRINCIPAL, TOOL, &given));
    now.fetch_sub(1, Ordering::Relaxed);
    assert!(gate.consume(&token, PRINCIPAL, TOOL, &given));
}

#[test]
fn rejects_tampered_and_forged_tokens() {
    let (gate, _) = gate();
    let given = arguments("a");
    let token = gate.issue(PRINCIPAL, TOOL, &given);
    let parts: Vec<&str> = token.split('.').collect();
    let expires: i64 = parts[1].parse().unwrap();
    let forged = [
        String::new(),
        "mpc1".to_owned(),
        "mpc1...".to_owned(),
        format!("mpc1.{}.{}.{}", expires + 600, parts[2], parts[3]),
        format!("mpc1.0{expires}.other.{}", parts[3]),
        format!("mpc1.+{expires}.{}.{}", parts[2], parts[3]),
        format!("mpc1.{expires}.{}.{}", parts[2], parts[3].to_uppercase()),
        format!("mpc1.{expires}.{}.{}", parts[2], &parts[3][1..]),
        format!("mpc2.{expires}.{}.{}", parts[2], parts[3]),
        format!("{token}.x"),
        format!(" {token}"),
    ];
    for forged in forged {
        assert!(!gate.consume(&forged, PRINCIPAL, TOOL, &given), "{forged}");
    }
    // 别的进程（密钥不同）签发的令牌无效。
    let other = ConfirmationGate::default().issue(PRINCIPAL, TOOL, &given);
    assert!(!gate.consume(&other, PRINCIPAL, TOOL, &given));
    assert!(gate.consume(&token, PRINCIPAL, TOOL, &given));
}
