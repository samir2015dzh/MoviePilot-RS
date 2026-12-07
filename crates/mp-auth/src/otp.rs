//! TOTP 二次验证：Python `app/application/security/otp.py`（`OtpUtils`）与 pyotp 2.x 的细节。
//!
//! - 密钥为 32 个 base32 字符；绑定 URI 与 `pyotp.TOTP(secret).provisioning_uri(name="MoviePilot",
//!   issuer_name="MoviePilot(<用户名>)")` 逐字节一致。
//! - 校验固定 6 位、SHA1、30 秒窗口，只接受当前窗口（`valid_window=0`）；比较前两边都做 NFKC
//!   规范化（全角数字可以通过），与 `pyotp.utils.strings_equal` 一致。
//! - `is_legal`/`get_secret` 先按 `pyotp.parse_uri` 解析 URI（含它对标签、参数的各项检查），
//!   只取其中的密钥，忽略 URI 里的位数、算法与周期。

use ring::hmac;
use ring::rand::{SecureRandom, SystemRandom};
use std::fmt::Write as _;
use unicode_normalization::UnicodeNormalization;

const BASE32_ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
const DIGITS: u32 = 6;
const INTERVAL: i64 = 30;

/// 生成 TOTP 密钥及绑定 URI（Python `OtpUtils.generate_secret_key`）。
///
/// # Panics
///
/// 系统随机数源不可用时。
#[must_use]
pub fn generate_secret_key(username: &str) -> (String, String) {
    let mut bytes = [0u8; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .expect("系统随机数不可用");
    // 256 是 32 的整数倍，取模不引入偏差。
    let secret: String = bytes
        .iter()
        .map(|b| char::from(BASE32_ALPHABET[usize::from(b % 32)]))
        .collect();
    let uri = provisioning_uri(&secret, username);
    (secret, uri)
}

/// `pyotp.TOTP(secret).provisioning_uri(name="MoviePilot", issuer_name="MoviePilot(<username>)")`。
#[must_use]
pub fn provisioning_uri(secret: &str, username: &str) -> String {
    let issuer = format!("MoviePilot({username})");
    format!(
        "otpauth://totp/{}:{}?secret={}&issuer={}",
        quote(&issuer, b"/"),
        quote("MoviePilot", b"/"),
        quote(secret, b""),
        quote(&issuer, b"")
    )
}

/// 用当前时间校验验证码（Python `OtpUtils.check`；任何异常都视为失败）。
#[must_use]
pub fn check(secret: &str, code: &str) -> bool {
    check_at(secret, code, crate::token::unix_now())
}

/// 在指定 Unix 时间校验验证码。
#[must_use]
pub fn check_at(secret: &str, code: &str, unix_time: f64) -> bool {
    #[allow(clippy::cast_possible_truncation)]
    let counter = (unix_time.trunc() as i64).div_euclid(INTERVAL);
    let Some(expected) = totp_at_counter(secret, counter) else {
        return false;
    };
    let left: String = code.nfkc().collect();
    let right: String = expected.nfkc().collect();
    crate::lax::constant_time_eq(left.as_bytes(), right.as_bytes())
}

/// 指定时间的 6 位验证码；密钥不是合法 base32 时为 `None`。
#[must_use]
pub fn code_at(secret: &str, unix_time: i64) -> Option<String> {
    totp_at_counter(secret, unix_time.div_euclid(INTERVAL))
}

fn totp_at_counter(secret: &str, counter: i64) -> Option<String> {
    let counter = u64::try_from(counter).ok()?;
    let key = byte_secret(secret)?;
    let tag = hmac::sign(
        &hmac::Key::new(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, &key),
        &counter.to_be_bytes(),
    );
    let digest = tag.as_ref();
    let offset = usize::from(digest[digest.len() - 1] & 0x0f);
    let code = (u32::from(digest[offset]) & 0x7f) << 24
        | u32::from(digest[offset + 1]) << 16
        | u32::from(digest[offset + 2]) << 8
        | u32::from(digest[offset + 3]);
    Some(format!(
        "{:0width$}",
        code % 10u32.pow(DIGITS),
        width = DIGITS as usize
    ))
}

/// pyotp `byte_secret`：补齐 `=` 到 8 的倍数后按 `base64.b32decode(casefold=True)` 解码。
fn byte_secret(secret: &str) -> Option<Vec<u8>> {
    let mut text = secret.to_owned();
    while !text.len().is_multiple_of(8) {
        text.push('=');
    }
    b32decode(&text)
}

/// Python `base64.b32decode(s, casefold=True)`。
fn b32decode(text: &str) -> Option<Vec<u8>> {
    if !text.is_ascii() || !text.len().is_multiple_of(8) {
        return None;
    }
    let upper = text.to_ascii_uppercase();
    let stripped = upper.trim_end_matches('=');
    let pad = upper.len() - stripped.len();
    if !matches!(pad, 0 | 1 | 3 | 4 | 6) {
        return None;
    }
    let mut out = Vec::with_capacity(upper.len() * 5 / 8);
    let mut acc: u64 = 0;
    let mut bits = 0;
    for b in stripped.bytes() {
        let value = BASE32_ALPHABET.iter().position(|&c| c == b)?;
        acc = (acc << 5) | value as u64;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            #[allow(clippy::cast_possible_truncation)]
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

/// URI 中的密钥（Python `OtpUtils.get_secret`，失败时为空字符串）。
#[must_use]
pub fn get_secret(otp_uri: &str) -> String {
    parse_uri_secret(otp_uri).unwrap_or_default()
}

/// 用 URI 中的密钥校验验证码（Python `OtpUtils.is_legal`）。
#[must_use]
pub fn is_legal(otp_uri: &str, password: &str) -> bool {
    parse_uri_secret(otp_uri).is_some_and(|secret| check(&secret, password))
}

/// `pyotp.parse_uri(uri).secret`；URI 不合法时为 `None`。
#[must_use]
pub fn parse_uri_secret(uri: &str) -> Option<String> {
    let unquoted = unquote(uri);
    let parsed = urlsplit(&unquoted);
    if parsed.scheme != "otpauth" {
        return None;
    }
    let account = parsed.path.get(1..).unwrap_or("");
    let label_issuer = split_label(account);

    let mut issuer = label_issuer;
    let mut secret: Option<String> = None;
    let mut encoder: Option<String> = None;
    let mut digits: Option<i128> = None;
    let mut has_counter = false;
    let mut has_period = false;
    for (key, value) in parse_qsl(&parsed.query) {
        match key.as_str() {
            "secret" => secret = Some(value),
            "issuer" => {
                if issuer.as_ref().is_some_and(|i| *i != value) {
                    return None;
                }
                issuer = Some(value);
            }
            "algorithm" => {
                if !matches!(value.as_str(), "SHA1" | "SHA256" | "SHA512") {
                    return None;
                }
            }
            "encoder" => encoder = Some(value),
            "digits" => digits = Some(mp_config::parse_py_int(&value)?),
            "period" => {
                mp_config::parse_py_int(&value)?;
                has_period = true;
            }
            "counter" => {
                mp_config::parse_py_int(&value)?;
                has_counter = true;
            }
            "image" => {}
            _ => return None,
        }
    }
    let steam = encoder.as_deref() == Some("steam");
    if !steam && digits.is_some_and(|d| !(6..=8).contains(&d)) {
        return None;
    }
    let secret = secret.filter(|s| !s.is_empty())?;
    if steam {
        return Some(secret);
    }
    // TOTP 不接受 counter 参数、HOTP 不接受 period 参数（Python 构造对象时 TypeError）。
    match parsed.netloc.as_str() {
        "totp" if !has_counter => Some(secret),
        "hotp" if !has_period => Some(secret),
        _ => None,
    }
}

/// `re.split(":|%3A", path, maxsplit=1)`：返回标签中的发行方（有分隔符时）。
fn split_label(account: &str) -> Option<String> {
    let colon = account.find(':');
    let encoded = account.find("%3A");
    let index = match (colon, encoded) {
        (Some(c), Some(e)) => c.min(e),
        (Some(i), None) | (None, Some(i)) => i,
        (None, None) => return None,
    };
    Some(account[..index].to_owned())
}

struct SplitUrl {
    scheme: String,
    netloc: String,
    path: String,
    query: String,
}

/// Python `urllib.parse.urlsplit` 的子集（scheme、netloc、path、query）。
fn urlsplit(url: &str) -> SplitUrl {
    let cleaned: String = url
        .trim_start_matches(|c: char| c <= ' ')
        .chars()
        .filter(|c| !matches!(c, '\t' | '\r' | '\n'))
        .collect();
    let mut rest = cleaned.as_str();
    let mut scheme = String::new();
    if let Some(i) = rest.find(':')
        && i > 0
        && rest.as_bytes()[0].is_ascii_alphabetic()
        && rest[..i]
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    {
        scheme = rest[..i].to_ascii_lowercase();
        rest = &rest[i + 1..];
    }
    let mut netloc = String::new();
    if let Some(after) = rest.strip_prefix("//") {
        let end = after.find(['/', '?', '#']).unwrap_or(after.len());
        after[..end].clone_into(&mut netloc);
        rest = &after[end..];
    }
    if let Some(i) = rest.find('#') {
        rest = &rest[..i];
    }
    let (path, query) = match rest.split_once('?') {
        Some((p, q)) => (p, q),
        None => (rest, ""),
    };
    SplitUrl {
        scheme,
        netloc,
        path: path.to_owned(),
        query: query.to_owned(),
    }
}

/// Python `urllib.parse.parse_qsl(qs)`（`keep_blank_values=False`）。
fn parse_qsl(query: &str) -> Vec<(String, String)> {
    query
        .split('&')
        .filter_map(|pair| {
            let (name, value) = pair.split_once('=')?;
            if value.is_empty() {
                return None;
            }
            Some((
                unquote(&name.replace('+', " ")),
                unquote(&value.replace('+', " ")),
            ))
        })
        .collect()
}

/// Python `urllib.parse.unquote`：`%XX` 序列按 UTF-8 解码（非法字节替换为 U+FFFD），不合法的 `%` 原样保留。
#[must_use]
pub fn unquote(text: &str) -> String {
    if !text.contains('%') {
        return text.to_owned();
    }
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut pending: Vec<u8> = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && bytes[i + 1].is_ascii_hexdigit()
            && bytes[i + 2].is_ascii_hexdigit()
        {
            let hex = &text[i + 1..i + 3];
            pending.push(u8::from_str_radix(hex, 16).unwrap_or_default());
            i += 3;
            continue;
        }
        if !pending.is_empty() {
            out.push_str(&String::from_utf8_lossy(&pending));
            pending.clear();
        }
        let c = text[i..].chars().next().unwrap_or_default();
        out.push(c);
        i += c.len_utf8();
    }
    out.push_str(&String::from_utf8_lossy(&pending));
    out
}

/// Python `urllib.parse.quote(text, safe)`：UTF-8 编码后，除字母数字、`_.-~` 与 `safe` 外全部转义（大写十六进制）。
#[must_use]
pub fn quote(text: &str, safe: &[u8]) -> String {
    let mut out = String::with_capacity(text.len());
    for &b in text.as_bytes() {
        if b.is_ascii_alphanumeric() || b"_.-~".contains(&b) || safe.contains(&b) {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc6238_sha1_vector() {
        // RFC 6238 附录 B 的 SHA1 密钥 "12345678901234567890" 的 base32，取 6 位。
        let secret = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";
        assert_eq!(code_at(secret, 59).as_deref(), Some("287082"));
        assert_eq!(code_at(secret, 1_111_111_109).as_deref(), Some("081804"));
    }

    #[test]
    fn unquote_matches_python() {
        assert_eq!(unquote("a%20b%E4%B8%AD%zz%"), "a b中%zz%");
        assert_eq!(unquote("%E4%B8"), "\u{fffd}");
        assert_eq!(unquote("%41%42c"), "ABc");
    }
}
