//! 工具调用的二次确认（Python `app/agent/policy/confirmation.py`）。
//!
//! 需要确认的调用第一次到达时不执行，而是签发一个短时、单次的令牌。令牌用进程内随机密钥做 HMAC-SHA256，绑定调用主体、
//! 工具名与全部参数的指纹；重启后全部失效。
//!
//! 与 Python 版的有意差异：已核销记录在令牌过期前不会被淘汰。Python 超过 4096 条时丢弃最早的记录，被丢弃的令牌在剩余
//! 有效期内可以再用一次。

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};

use mp_core::pyjson::{DumpOptions, dumps};
use ring::rand::{SecureRandom, SystemRandom};
use ring::{digest, hmac};
use serde_json::{Map, Value, json};

/// 调用参数中携带确认令牌的字段名，执行前移除。
pub const TOKEN_FIELD: &str = "confirmation_token";
/// 令牌的有效秒数。
pub const TTL_SECONDS: i64 = 300;
const PREFIX: &str = "mpc1";

type Clock = Box<dyn Fn() -> f64 + Send + Sync>;

/// 令牌字段的 JSON Schema。
#[must_use]
pub fn token_schema() -> Value {
    json!({
        "type": "string",
        "description": "仅当上一次相同调用返回 confirmation_required 时，原样回传其中的 confirmation_token \
                        以确认执行；令牌单次有效、短时过期且绑定本次参数。",
    })
}

/// 签发与核销确认令牌。
pub struct ConfirmationGate {
    key: hmac::Key,
    clock: Clock,
    consumed: Mutex<HashMap<String, i64>>,
}

impl std::fmt::Debug for ConfirmationGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ConfirmationGate")
    }
}

impl Default for ConfirmationGate {
    fn default() -> Self {
        Self::new(&random::<32>(), Box::new(mp_auth::token::unix_now))
    }
}

fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0; N];
    SystemRandom::new()
        .fill(&mut bytes)
        .expect("系统随机数不可用");
    bytes
}

fn fingerprint(arguments: &Map<String, Value>) -> String {
    let canonical = dumps(
        &Value::Object(arguments.clone()),
        &DumpOptions::SORTED_COMPACT_UNICODE,
    );
    mp_auth::lax::hex(digest::digest(&digest::SHA256, canonical.as_bytes()).as_ref())
}

impl ConfirmationGate {
    /// 指定签名密钥与时间来源（测试用；正式运行用 [`Default`]）。
    #[must_use]
    pub fn new(secret: &[u8], clock: Clock) -> Self {
        Self {
            key: hmac::Key::new(hmac::HMAC_SHA256, secret),
            clock,
            consumed: Mutex::default(),
        }
    }

    fn message(
        principal: &str,
        tool: &str,
        arguments: &Map<String, Value>,
        expires: i64,
        nonce: &str,
    ) -> String {
        format!(
            "{principal}\n{tool}\n{}\n{expires}\n{nonce}",
            fingerprint(arguments)
        )
    }

    /// 为一次待确认的调用签发令牌；`arguments` 不含令牌字段。
    #[must_use]
    pub fn issue(&self, principal: &str, tool: &str, arguments: &Map<String, Value>) -> String {
        self.issue_with(
            principal,
            tool,
            arguments,
            &mp_auth::token::b64url(&random::<12>()),
        )
    }

    /// 用指定的随机数签发（对拍用）。
    #[must_use]
    pub fn issue_with(
        &self,
        principal: &str,
        tool: &str,
        arguments: &Map<String, Value>,
        nonce: &str,
    ) -> String {
        #[expect(clippy::cast_possible_truncation, reason = "时间戳取整秒")]
        let expires = (self.clock)() as i64 + TTL_SECONDS;
        let message = Self::message(principal, tool, arguments, expires, nonce);
        let signature = hmac::sign(&self.key, message.as_bytes());
        format!(
            "{PREFIX}.{expires}.{nonce}.{}",
            mp_auth::lax::hex(signature.as_ref())
        )
    }

    /// 校验并核销令牌：未过期、签名与主体、工具、参数一致，并且是第一次使用。
    #[must_use]
    pub fn consume(
        &self,
        token: &str,
        principal: &str,
        tool: &str,
        arguments: &Map<String, Value>,
    ) -> bool {
        let parts: Vec<&str> = token.split('.').collect();
        let [PREFIX, expires, nonce, signature] = parts[..] else {
            return false;
        };
        if expires.is_empty() || !expires.bytes().all(|byte| byte.is_ascii_digit()) {
            return false;
        }
        let Ok(expires) = expires.parse::<i64>() else {
            return false;
        };
        #[expect(clippy::cast_possible_truncation, reason = "时间戳取整秒")]
        let now = (self.clock)().ceil() as i64;
        if expires < now {
            return false;
        }
        let message = Self::message(principal, tool, arguments, expires, nonce);
        let expected = mp_auth::lax::hex(hmac::sign(&self.key, message.as_bytes()).as_ref());
        if !mp_auth::lax::constant_time_eq(expected.as_bytes(), signature.as_bytes()) {
            return false;
        }
        let mut consumed = self.consumed.lock().unwrap_or_else(PoisonError::into_inner);
        consumed.retain(|_, expires| *expires >= now);
        if consumed.contains_key(nonce) {
            return false;
        }
        consumed.insert(nonce.to_owned(), expires);
        true
    }
}
