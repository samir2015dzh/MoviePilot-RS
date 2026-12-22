//! 自由文本里的凭据：图片数据地址、私钥、认证请求头、网址口令、赋值写法与已知令牌格式。

use std::sync::LazyLock;

use base64::Engine;
use base64::alphabet;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use mp_config::is_py_space;
use regex::{Captures, Regex};

use super::{MAX_TEXT_CHARS, REDACTED, assign, uri};
use crate::py;

fn pattern(text: &str) -> Regex {
    // Python 的 `\s` 还包括 \x1c 到 \x1f。
    let text = text
        .replace(r"[^\s", r"[^\s\x1c-\x1f")
        .replace(r"\s*", r"[\s\x1c-\x1f]*")
        .replace(r"\s+", r"[\s\x1c-\x1f]+");
    Regex::new(&text).expect("内置表达式")
}

static IMAGE_DATA: LazyLock<Regex> =
    LazyLock::new(|| pattern(r#"(?i)data:image/[a-z0-9.+-]+(?:;[^\s,"'<>]*)?,[^\s"'<>]+"#));
static PRIVATE_KEY: LazyLock<Regex> = LazyLock::new(|| {
    pattern(r"(?s)-----BEGIN [^-]*PRIVATE KEY-----.*?-----END [^-]*PRIVATE KEY-----")
});
static PRIVATE_KEY_OPEN: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?s)-----BEGIN [^-]*PRIVATE KEY-----.*"));
static HEADER: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"(?i)(\b(?:authorization|proxy-authorization|cookie|set-cookie|x-api-key|api[_-]?key|api[_-]?token)\s*[:=]\s*)[^\r\n]+",
    )
});
static BEARER: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)(\bbearer\s+)[^\s,;]+"));
static BASIC: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?i)(\bbasic\s+)([A-Za-z0-9+/]+={0,2})"));
static OPENAI_KEY: LazyLock<Regex> = LazyLock::new(|| pattern(r"\bsk-[A-Za-z0-9_-]{8,}\b"));

const BASE64: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new()
        .with_decode_allow_trailing_bits(true)
        .with_decode_padding_mode(DecodePaddingMode::RequireCanonical),
);

/// 只遮住能解出“用户名:口令”的 Basic 凭据；被截断的文本末尾一律遮住。
fn basic(captures: &Captures<'_>, text: &str, truncated: bool) -> String {
    let whole = &captures[0];
    let token = &captures[2];
    let end = captures.get(0).map_or(0, |found| found.end());
    let next = text[end..].chars().next();
    if next.is_some_and(|char| char.is_ascii_alphanumeric() || matches!(char, '+' | '/' | '=')) {
        return whole.to_owned();
    }
    let hidden = format!("{}{REDACTED}", &captures[1]);
    if truncated && next.is_none() {
        return hidden;
    }
    if token.len() % 4 == 1 {
        return whole.to_owned();
    }
    let padded = format!("{token}{}", "=".repeat((4 - token.len() % 4) % 4));
    match BASE64.decode(padded) {
        Ok(decoded) if decoded.contains(&b':') => hidden,
        _ => whole.to_owned(),
    }
}

/// 清理一段文本；超过上限时截断并注明（Python `_sanitize_text`）。
pub(super) fn sanitize(value: &str, truncated_input: bool) -> String {
    let bounded = py::head(value, MAX_TEXT_CHARS);
    let truncated = truncated_input || bounded.len() < value.len();
    let truncated_json = truncated
        && bounded
            .trim_start_matches(is_py_space)
            .starts_with(['{', '[']);
    let text = IMAGE_DATA.replace_all(bounded, REDACTED);
    let text = PRIVATE_KEY.replace_all(&text, REDACTED);
    let text = PRIVATE_KEY_OPEN.replace_all(&text, REDACTED);
    let text = HEADER.replace_all(&text, "${1}***");
    let text = BEARER.replace_all(&text, "${1}***");
    let text = BASIC.replace_all(&text, |captures: &Captures<'_>| {
        basic(captures, &text, truncated)
    });
    let text = uri::sanitize(&text, truncated);
    let text = assign::sanitize(&text, truncated_json);
    let text = OPENAI_KEY.replace_all(&text, REDACTED);
    if truncated {
        format!("{text}<truncated>")
    } else {
        text.into_owned()
    }
}
