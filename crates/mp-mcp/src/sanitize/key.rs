//! 字段名是否承载凭据（Python `_is_secret_key` 与 `app/application/security/secrets.py`）。

use mp_config::py_strip;

/// 只看字段名的末尾部分，限制扫描成本。
const MAX_KEY_CHARS: usize = 256;
const SECRET_KEYS: [&str; 16] = [
    "access_token",
    "api_key",
    "api_token",
    "authorization",
    "client_secret",
    "cookie",
    "passkey",
    "passwd",
    "password",
    "private_key",
    "pwd",
    "refresh_token",
    "screenshot_base64",
    "secret",
    "secret_access_key",
    "token",
];
const COMPACT_SUFFIXES: [&str; 12] = [
    "apikey",
    "authorization",
    "cookie",
    "passkey",
    "passwd",
    "password",
    "privatekey",
    "pwd",
    "secret",
    "secretaccesskey",
    "secretkey",
    "token",
];
const CONTAINERS: [&str; 4] = ["auth", "authentication", "credential", "credentials"];
const SETTING_FIELDS: [&str; 18] = [
    "access_token",
    "api_key",
    "apikey",
    "api_token",
    "auth_header",
    "authorization",
    "client_secret",
    "cookie",
    "passkey",
    "passwd",
    "password",
    "private_key",
    "pwd",
    "refresh_token",
    "secret",
    "secret_access_key",
    "secret_key",
    "token",
];
const SETTING_NAMES: [&str; 3] = [
    "cookiecloud_key",
    "ai_agent_knowledge",
    "transfer_webhook_url",
];

fn tail(text: &str) -> &str {
    text.char_indices()
        .rev()
        .nth(MAX_KEY_CHARS - 1)
        .map_or(text, |(index, _)| &text[index..])
}

fn snake_case(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut spaced = String::new();
    for (index, &char) in chars.iter().enumerate() {
        if index > 0 && char.is_ascii_uppercase() {
            let before = chars[index - 1];
            let acronym = before.is_ascii_uppercase()
                && chars.get(index + 1).is_some_and(char::is_ascii_lowercase);
            if acronym || before.is_ascii_lowercase() || before.is_ascii_digit() {
                spaced.push('_');
            }
        }
        spaced.push(char);
    }
    let mut out = String::new();
    for char in spaced.to_lowercase().chars() {
        if char.is_ascii_lowercase() || char.is_ascii_digit() {
            out.push(char);
        } else if !out.is_empty() && !out.ends_with('_') {
            out.push('_');
        }
    }
    if out.ends_with('_') {
        out.pop();
    }
    out
}

/// 字段名转成可比较的 `snake_case`（Python `_normalize_key`）。
pub(super) fn normalize(key: &str) -> String {
    snake_case(py_strip(tail(key)))
}

fn ends_with_word(text: &str, word: &str) -> bool {
    text.strip_suffix(word)
        .is_some_and(|rest| rest.ends_with('_'))
}

/// 字段是否承载凭据原值，不误伤 `token_count` 这类统计字段。
#[must_use]
pub fn is_secret_key(key: &str) -> bool {
    let normalized = normalize(key);
    if SECRET_KEYS.contains(&normalized.as_str())
        || CONTAINERS
            .iter()
            .any(|word| normalized == *word || ends_with_word(&normalized, word))
    {
        return true;
    }
    let compact = normalized.replace('_', "");
    matches!(compact.as_str(), "oauth" | "oauth2")
        || COMPACT_SUFFIXES
            .iter()
            .any(|suffix| compact.ends_with(suffix))
}

/// 设置项名称是否属于凭据（Python `is_secret_setting_key`）。
#[must_use]
pub fn is_secret_setting_key(key: &str) -> bool {
    let normalized = snake_case(tail(py_strip(key)));
    SETTING_NAMES.contains(&normalized.as_str())
        || normalized.ends_with("_encrypt_key")
        || SETTING_FIELDS
            .iter()
            .any(|name| normalized == *name || ends_with_word(&normalized, name))
}
