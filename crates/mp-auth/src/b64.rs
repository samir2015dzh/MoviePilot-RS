//! 与 Python `base64.urlsafe_b64decode`（非严格模式的 `binascii.a2b_base64`）逐字节一致的解码。
//!
//! Python 版的令牌、凭证 ID、挑战值都靠这个宽松解码：忽略字母表以外的字符，数据满两位后遇到足够的
//! `=` 即结束，末尾不完整的分组报错。Rust 的 base64 crate 没有这种模式，这里照 `CPython` 实现移植。

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;

/// 解码 base64url（`-`/`_` 与 `+`/`/` 都接受）；非 ASCII 输入或分组不完整时返回 `None`。
#[must_use]
pub fn py_urlsafe_b64decode(text: &str) -> Option<Vec<u8>> {
    if !text.is_ascii() {
        return None;
    }
    decode_bytes(text.as_bytes())
}

/// 对字节串解码（Python 传入 `bytes` 时的行为：非 ASCII 字节与其他非字母表字符一样被忽略）。
#[must_use]
pub fn decode_bytes(text: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() / 4 * 3 + 3);
    let mut quad_pos = 0u8;
    let mut left = 0u8;
    let mut pads = 0u8;
    for &byte in text {
        if byte == b'=' {
            if quad_pos >= 2 {
                pads += 1;
                if quad_pos + pads >= 4 {
                    return Some(out);
                }
            }
            continue;
        }
        let Some(value) = sextet(byte) else {
            continue;
        };
        pads = 0;
        match quad_pos {
            0 => {
                left = value;
                quad_pos = 1;
            }
            1 => {
                out.push((left << 2) | (value >> 4));
                left = value & 0x0f;
                quad_pos = 2;
            }
            2 => {
                out.push((left << 4) | (value >> 2));
                left = value & 0x03;
                quad_pos = 3;
            }
            _ => {
                out.push((left << 6) | value);
                left = 0;
                quad_pos = 0;
            }
        }
    }
    (quad_pos == 0).then_some(out)
}

fn sextet(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' | b'-' => Some(62),
        b'/' | b'_' => Some(63),
        _ => None,
    }
}

/// webauthn 的 `base64url_to_bytes`：末尾补 `===` 再宽松解码。
#[must_use]
pub fn base64url_to_bytes(text: &str) -> Option<Vec<u8>> {
    py_urlsafe_b64decode(&format!("{text}==="))
}

/// `PyJWT` `base64url_decode`：按长度补齐 `=` 后宽松解码（输入为 UTF-8 编码后的字节）。
#[must_use]
pub fn jwt_decode(segment: &str) -> Option<Vec<u8>> {
    let mut bytes = segment.as_bytes().to_vec();
    let rem = bytes.len() % 4;
    if rem > 0 {
        bytes.extend(std::iter::repeat_n(b'=', 4 - rem));
    }
    decode_bytes(&bytes)
}

/// 不带填充的 base64url 编码。
#[must_use]
pub fn encode(data: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_cpython_non_strict_mode() {
        assert_eq!(py_urlsafe_b64decode("YWJj").unwrap(), b"abc");
        assert_eq!(py_urlsafe_b64decode("YWI=").unwrap(), b"ab");
        assert_eq!(py_urlsafe_b64decode("YWI").ok_or(()), Err(()));
        assert_eq!(py_urlsafe_b64decode("YWI==junk").unwrap(), b"ab");
        assert_eq!(py_urlsafe_b64decode("Y W\nJj").unwrap(), b"abc");
        assert_eq!(py_urlsafe_b64decode("!!!!").unwrap(), b"");
        assert!(py_urlsafe_b64decode("A").is_none());
        assert!(py_urlsafe_b64decode("é").is_none());
        assert_eq!(base64url_to_bytes("YWI").unwrap(), b"ab");
        assert!(base64url_to_bytes("AAAAA").is_none());
    }
}
