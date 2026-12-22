//! `CryptoJS` 兼容的 AES 解密（Python `CryptoJsUtils.decrypt` 与 `CookieCloudHelper` 的密钥规则）。
//!
//! 载荷是 `Salted__` 加 8 字节盐加密文的 Base64；密钥与初始化向量由 `EVP_BytesToKey`（MD5）派生，算法为
//! AES-256-CBC。与 Python 一样不校验填充，只按最后一个字节截断，因此密码错误通常表现为 UTF-8 或 JSON 错误。

use cbc::cipher::block_padding::NoPadding;
use cbc::cipher::{BlockModeDecrypt as _, KeyIvInit as _};
use md5::{Digest as _, Md5};
use mp_media::douban::json::loads;
use serde_json::Value;

/// 载荷 JSON 的嵌套上限：解析与释放都是递归的，超深载荷不能耗尽线程栈。
pub const MAX_JSON_DEPTH: usize = 128;

const PREFIX: &[u8] = b"Salted__";
const BLOCK: usize = 16;

/// 解密口令：`md5("{uuid}-{password}")` 十六进制摘要的前 16 个字符。
#[must_use]
pub fn crypt_key(uuid: &str, password: &str) -> String {
    let mut digest = hex::encode(Md5::digest(format!("{uuid}-{password}")));
    digest.truncate(16);
    digest
}

/// `EVP_BytesToKey`（MD5，迭代一次）：32 字节密钥与 16 字节初始化向量。
fn bytes_to_key(passphrase: &[u8], salt: [u8; 8]) -> ([u8; 32], [u8; 16]) {
    let mut output = [0_u8; 48];
    let mut last: Option<[u8; 16]> = None;
    for chunk in output.chunks_exact_mut(16) {
        let mut hasher = Md5::new();
        if let Some(last) = last {
            hasher.update(last);
        }
        hasher.update(passphrase);
        hasher.update(salt);
        let digest: [u8; 16] = hasher.finalize().into();
        chunk.copy_from_slice(&digest);
        last = Some(digest);
    }
    let mut key = [0; 32];
    let mut iv = [0; 16];
    key.copy_from_slice(&output[..32]);
    iv.copy_from_slice(&output[32..]);
    (key, iv)
}

fn base64_digit(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

/// Python 3.14 `base64.b64decode`（非严格）：忽略字母表以外的字节，填充之后的内容继续解码。
fn b64decode(data: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(data.len() / 4 * 3);
    let (mut quad, mut left, mut pads) = (0_u8, 0_u8, 0_usize);
    for &byte in data {
        if byte == b'=' {
            pads += usize::from(quad >= 2);
            continue;
        }
        let Some(digit) = base64_digit(byte) else {
            continue;
        };
        pads = 0;
        match quad {
            0 => left = digit,
            1 => {
                out.push((left << 2) | (digit >> 4));
                left = digit & 0x0f;
            }
            2 => {
                out.push((left << 4) | (digit >> 2));
                left = digit & 0x03;
            }
            _ => out.push((left << 6) | digit),
        }
        quad = (quad + 1) % 4;
    }
    match quad {
        0 => Ok(out),
        2 | 3 if usize::from(quad) + pads >= 4 => Ok(out),
        1 => Err(format!(
            "Invalid base64-encoded string: number of data characters ({}) cannot be 1 more than a multiple of 4",
            out.len() / 3 * 4 + 1
        )),
        _ => Err("Incorrect padding".to_owned()),
    }
}

/// 解密载荷。
///
/// # Errors
///
/// 不是有效载荷，文案同 Python 异常。
pub fn decrypt(encrypted: &str, passphrase: &[u8]) -> Result<Vec<u8>, String> {
    let data = b64decode(encrypted.as_bytes())?;
    let Some(rest) = data.strip_prefix(PREFIX) else {
        return Err("Invalid encrypted data format".to_owned());
    };
    // Python `assert len(salt) == 8, len(salt)`。
    let Some((salt, cipher)) = rest.split_first_chunk::<8>() else {
        return Err(rest.len().to_string());
    };
    if cipher.len() % BLOCK != 0 {
        return Err("Data must be padded to 16 byte boundary in CBC mode".to_owned());
    }
    let (key, iv) = bytes_to_key(passphrase, *salt);
    let mut plain = cbc::Decryptor::<aes::Aes256>::new(&key.into(), &iv.into())
        .decrypt_padded_vec::<NoPadding>(cipher)
        .map_err(|e| e.to_string())?;
    let Some(&padding) = plain.last() else {
        return Err("index out of range".to_owned());
    };
    // Python `data[:-n]`：n 为 0 时得到空串。
    let keep = match padding {
        0 => 0,
        n => plain.len().saturating_sub(usize::from(n)),
    };
    plain.truncate(keep);
    Ok(plain)
}

/// 括号嵌套是否超过上限（跳过字符串内容）。
fn too_deep(bytes: &[u8]) -> bool {
    let (mut depth, mut in_string, mut escaped) = (0_usize, false, false);
    for &byte in bytes {
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'[' | b'{' => {
                depth += 1;
                if depth > MAX_JSON_DEPTH {
                    return true;
                }
            }
            b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    false
}

/// `json.loads(bytes)`，带嵌套上限。
///
/// # Errors
///
/// 编码、语法错误或嵌套过深。
pub fn parse_json(bytes: &[u8]) -> Result<Value, String> {
    if too_deep(bytes) {
        return Err("maximum recursion depth exceeded".to_owned());
    }
    loads(bytes).map_err(|e| e.to_string())
}

/// `json.loads(str)`：与 [`parse_json`] 相同，但开头的 BOM 是错误。
///
/// # Errors
///
/// 编码、语法错误或嵌套过深。
pub fn parse_text(bytes: &[u8]) -> Result<Value, String> {
    if bytes.starts_with(b"\xef\xbb\xbf") && std::str::from_utf8(bytes).is_ok() {
        return Err(
            "Unexpected UTF-8 BOM (decode using utf-8-sig): line 1 column 1 (char 0)".to_owned(),
        );
    }
    parse_json(bytes)
}

/// 解密并解析载荷 JSON。
///
/// # Errors
///
/// 解密、编码或 JSON 错误，文案同 Python 异常。
pub fn decrypt_json(encrypted: &str, passphrase: &str) -> Result<Value, String> {
    parse_text(&decrypt(encrypted, passphrase.as_bytes())?)
}

#[cfg(test)]
mod tests {
    use super::{MAX_JSON_DEPTH, parse_json};

    #[test]
    fn nesting_is_bounded() {
        let nested = |n: usize| "[".repeat(n) + &"]".repeat(n);
        assert!(parse_json(nested(MAX_JSON_DEPTH).as_bytes()).is_ok());
        assert!(parse_json(nested(MAX_JSON_DEPTH + 1).as_bytes()).is_err());
        assert!(parse_json("[".repeat(1_000_000).as_bytes()).is_err());
        // 字符串里的括号不计入，转义引号不结束字符串。
        let text = format!(r#"{{"a": "\"{}"}}"#, "[".repeat(1000));
        assert!(parse_json(text.as_bytes()).is_ok());
    }
}
