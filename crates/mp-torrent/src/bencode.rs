//! 两套 bencode 读法，分别对应 Python 的两处实现：
//!
//! - [`decode_lenient`]：`torrentool` 的 `Bencode.read_string(..., byte_keys={'pieces'})`，用于取种子名和文件清单。
//!   它很宽松（截断的字符串、缺少结尾的整数都能读出值），这里逐条照搬，包括字典按键排序、重复键取最后值、
//!   非 UTF-8 文本按替换字符解码（`pieces` 的值保留字节）。
//! - [`value_end`]/[`dictionary_slices`]：`app/domain/torrent.py` 的 `_bencoded_value_end`/`_bencoded_dictionary`，
//!   严格校验并保留原始字节切片，用于计算 v1/v2 哈希。

use std::cmp::Ordering;

/// 解析失败（对应 Python 中被调用方吞掉的各类异常）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct BencodeError(pub String);

fn err<T>(msg: &str) -> Result<T, BencodeError> {
    Err(BencodeError(msg.to_owned()))
}

/// 嵌套层数上限。Python 的 `torrentool` 用显式栈不限深度，`_bencoded_value_end` 受递归上限（约 1000）约束；
/// 这里统一限制，避免远端内容耗尽栈空间。真实种子的嵌套不超过十层。
pub const MAX_DEPTH: usize = 512;

/// 解码出的 Python 值。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PyVal {
    /// 整数，规范化的十进制文本（无前导零，`-0` 记为 `0`）
    Int(String),
    /// 文本
    Str(String),
    /// 字节串（只有 `pieces` 键之后的非 UTF-8 值）
    Bytes(Vec<u8>),
    /// 列表
    List(Vec<PyVal>),
    /// 字典，已按键排序且键唯一
    Dict(Vec<(PyVal, PyVal)>),
}

impl PyVal {
    /// Python 真值。
    #[must_use]
    pub fn truthy(&self) -> bool {
        match self {
            Self::Int(v) => v != "0",
            Self::Str(v) => !v.is_empty(),
            Self::Bytes(v) => !v.is_empty(),
            Self::List(v) => !v.is_empty(),
            Self::Dict(v) => !v.is_empty(),
        }
    }

    /// 字典按文本键取值（`dict.get(key)`）。
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&PyVal> {
        match self {
            Self::Dict(items) => items
                .iter()
                .find(|(k, _)| matches!(k, Self::Str(s) if s == key))
                .map(|(_, v)| v),
            _ => None,
        }
    }
}

/// 栈上的项：值或容器起始标记。
#[derive(Debug)]
enum Item {
    Value(PyVal),
    DictMarker,
    ListMarker,
}

/// Python `int(text)`（十进制，`text` 为按 Latin-1 解码的字节）。
fn py_int(text: &[u8]) -> Result<String, BencodeError> {
    let is_space = |b: &u8| {
        matches!(
            *b,
            b'\t' | b'\n' | 0x0b | 0x0c | b'\r' | 0x1c..=0x1f | b' ' | 0x85 | 0xa0
        )
    };
    let start = text.iter().position(|b| !is_space(b)).unwrap_or(text.len());
    let end = text
        .iter()
        .rposition(|b| !is_space(b))
        .map_or(start, |i| i + 1);
    let mut body = &text[start..end];
    let mut negative = false;
    if let Some((&sign, rest)) = body.split_first()
        && matches!(sign, b'+' | b'-')
    {
        negative = sign == b'-';
        body = rest;
    }
    let invalid = || BencodeError("invalid literal for int() with base 10".to_owned());
    if body.is_empty() || !body[0].is_ascii_digit() || !body[body.len() - 1].is_ascii_digit() {
        return Err(invalid());
    }
    let mut digits = String::with_capacity(body.len());
    let mut previous_underscore = false;
    for &b in body {
        if b == b'_' {
            if previous_underscore {
                return Err(invalid());
            }
            previous_underscore = true;
        } else if b.is_ascii_digit() {
            previous_underscore = false;
            digits.push(char::from(b));
        } else {
            return Err(invalid());
        }
    }
    let trimmed = digits.trim_start_matches('0');
    if trimmed.is_empty() {
        return Ok("0".to_owned());
    }
    Ok(if negative {
        format!("-{trimmed}")
    } else {
        trimmed.to_owned()
    })
}

/// `parse_forward(till_char, sequence)`：返回（数值, 消耗的字节数）。
fn parse_forward(till: u8, sequence: &[u8]) -> Result<(String, usize), BencodeError> {
    let stop = sequence.iter().position(|&b| b == till);
    let (number, consumed) = match stop {
        Some(i) => (&sequence[..i], i + 1),
        // 没有终止符时读到末尾，索引停在最后一个字符再加一
        None => (sequence, sequence.len().max(1)),
    };
    let value = if number.is_empty() {
        "0".to_owned()
    } else {
        py_int(number)?
    };
    Ok((value, consumed))
}

fn compare_ints(a: &str, b: &str) -> Ordering {
    let (an, a_abs) = a.strip_prefix('-').map_or((false, a), |r| (true, r));
    let (bn, b_abs) = b.strip_prefix('-').map_or((false, b), |r| (true, r));
    match (an, bn) {
        (false, true) => Ordering::Greater,
        (true, false) => Ordering::Less,
        (negative, _) => {
            let magnitude = a_abs.len().cmp(&b_abs.len()).then_with(|| a_abs.cmp(b_abs));
            if negative {
                magnitude.reverse()
            } else {
                magnitude
            }
        }
    }
}

/// `create_dict`：两两成对（多出的一项丢弃）、按键排序（类型混杂或键不可哈希时报错）、重复键取最后值。
fn create_dict(items: Vec<PyVal>) -> Result<PyVal, BencodeError> {
    let mut pairs: Vec<(PyVal, PyVal)> = Vec::with_capacity(items.len() / 2);
    let mut iter = items.into_iter();
    while let (Some(k), Some(v)) = (iter.next(), iter.next()) {
        pairs.push((k, v));
    }
    if pairs
        .iter()
        .any(|(k, _)| matches!(k, PyVal::List(_) | PyVal::Dict(_)))
    {
        return err("unhashable type");
    }
    if pairs.len() > 1 {
        let kind = |v: &PyVal| std::mem::discriminant(v);
        let first = kind(&pairs[0].0);
        if pairs.iter().any(|(k, _)| kind(k) != first) {
            return err("'<' not supported between instances");
        }
    }
    pairs.sort_by(|(a, _), (b, _)| match (a, b) {
        (PyVal::Int(x), PyVal::Int(y)) => compare_ints(x, y),
        (PyVal::Str(x), PyVal::Str(y)) => x.cmp(y),
        (PyVal::Bytes(x), PyVal::Bytes(y)) => x.cmp(y),
        _ => Ordering::Equal,
    });
    let mut out: Vec<(PyVal, PyVal)> = Vec::with_capacity(pairs.len());
    for (k, v) in pairs {
        match out.last_mut() {
            Some(last) if last.0 == k => last.1 = v,
            _ => out.push((k, v)),
        }
    }
    Ok(PyVal::Dict(out))
}

/// 解码结果：单个值，或 Python 返回的「栈列表」（多个顶层值或未闭合容器）。
#[derive(Debug)]
pub enum Decoded {
    /// 恰好一个值
    One(PyVal),
    /// 栈上剩下的不是恰好一个值（空、多个值或包含未闭合容器标记）
    Stack {
        /// 栈是否为空
        empty: bool,
    },
}

/// `torrentool` `Bencode.read_string(content, byte_keys={'pieces'})`。
pub fn decode_lenient(mut encoded: &[u8]) -> Result<Decoded, BencodeError> {
    let mut items: Vec<Item> = Vec::new();
    let mut containers: Vec<bool> = Vec::new(); // true 为字典
    while let Some(&first) = encoded.first() {
        match first {
            b'd' | b'l' => {
                if containers.len() >= MAX_DEPTH {
                    return err("bencode 嵌套过深");
                }
                let is_dict = first == b'd';
                items.push(if is_dict {
                    Item::DictMarker
                } else {
                    Item::ListMarker
                });
                containers.push(is_dict);
                encoded = &encoded[1..];
            }
            b'i' => {
                let (number, consumed) = parse_forward(b'e', &encoded[1..])?;
                items.push(Item::Value(PyVal::Int(number)));
                encoded = encoded.get(consumed + 1..).unwrap_or(&[]);
            }
            b'0'..=b'9' => {
                let (length, consumed) = parse_forward(b':', encoded)?;
                let length: usize = length.parse().unwrap_or(usize::MAX);
                let end = consumed.saturating_add(length);
                let raw = encoded.get(consumed..end.min(encoded.len())).unwrap_or(&[]);
                let value = if let Ok(text) = std::str::from_utf8(raw) {
                    PyVal::Str(text.to_owned())
                } else {
                    let after_pieces =
                        matches!(items.last(), Some(Item::Value(PyVal::Str(k))) if k == "pieces");
                    if after_pieces {
                        PyVal::Bytes(raw.to_vec())
                    } else {
                        PyVal::Str(String::from_utf8_lossy(raw).into_owned())
                    }
                };
                items.push(Item::Value(value));
                encoded = encoded.get(end..).unwrap_or(&[]);
            }
            b'e' => {
                let Some(is_dict) = containers.pop() else {
                    return err("Unable to parse the rest of the data");
                };
                let mut values = Vec::new();
                loop {
                    match items.pop() {
                        Some(Item::Value(v)) => values.push(v),
                        Some(Item::DictMarker | Item::ListMarker) => break,
                        None => return err("Unable to parse the rest of the data"),
                    }
                }
                values.reverse();
                let container = if is_dict {
                    create_dict(values)?
                } else {
                    PyVal::List(values)
                };
                items.push(Item::Value(container));
                encoded = &encoded[1..];
            }
            other => {
                return Err(BencodeError(format!(
                    "Unable to interpret `{}` char.",
                    char::from(other)
                )));
            }
        }
    }
    if items.len() == 1 {
        if let Some(Item::Value(v)) = items.pop() {
            return Ok(Decoded::One(v));
        }
        return Ok(Decoded::Stack { empty: false });
    }
    Ok(Decoded::Stack {
        empty: items.is_empty(),
    })
}

/// `_bencoded_value_end`：跳过一个完整、严格合法的 bencode 值，返回其结束位置。
pub fn value_end(content: &[u8], offset: usize) -> Result<usize, BencodeError> {
    value_end_at(content, offset, 0)
}

fn find_from(content: &[u8], needle: u8, from: usize) -> Result<usize, BencodeError> {
    content
        .get(from..)
        .and_then(|rest| rest.iter().position(|&b| b == needle))
        .map(|i| i + from)
        .ok_or_else(|| BencodeError("substring not found".to_owned()))
}

fn is_canonical_uint(raw: &[u8]) -> bool {
    raw == b"0" || (!raw.is_empty() && raw[0] != b'0' && raw.iter().all(u8::is_ascii_digit))
}

fn value_end_at(content: &[u8], offset: usize, depth: usize) -> Result<usize, BencodeError> {
    if depth >= MAX_DEPTH {
        return err("maximum recursion depth exceeded");
    }
    let marker = content.get(offset).copied();
    match marker {
        Some(b'i') => {
            let end = find_from(content, b'e', offset + 1)?;
            let raw = &content[offset + 1..end];
            let digits = raw.strip_prefix(b"-").unwrap_or(raw);
            let valid = raw == b"0"
                || (!digits.is_empty()
                    && digits[0] != b'0'
                    && digits.iter().all(u8::is_ascii_digit));
            if !valid {
                return err("bencode 整数无效");
            }
            Ok(end + 1)
        }
        Some(b'd' | b'l') => {
            let is_dict = marker == Some(b'd');
            let mut offset = offset + 1;
            let mut keys: Vec<&[u8]> = Vec::new();
            while content.get(offset) != Some(&b'e') {
                if is_dict {
                    if !content.get(offset).is_some_and(u8::is_ascii_digit) {
                        return err("bencode 字典键无效");
                    }
                    let separator = find_from(content, b':', offset)?;
                    let key_end = value_end_at(content, offset, depth + 1)?;
                    let key = &content[separator + 1..key_end];
                    if keys.contains(&key) {
                        return err("bencode 字典键重复");
                    }
                    keys.push(key);
                    offset = key_end;
                }
                offset = value_end_at(content, offset, depth + 1)?;
            }
            Ok(offset + 1)
        }
        Some(b'0'..=b'9') => {
            let separator = find_from(content, b':', offset)?;
            let raw = &content[offset..separator];
            if !is_canonical_uint(raw) {
                return err("bencode 字符串长度无效");
            }
            let length: usize = std::str::from_utf8(raw)
                .ok()
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| BencodeError("bencode 字符串不完整".to_owned()))?;
            let end = separator
                .checked_add(1)
                .and_then(|start| start.checked_add(length))
                .filter(|&end| end <= content.len())
                .ok_or_else(|| BencodeError("bencode 字符串不完整".to_owned()))?;
            Ok(end)
        }
        _ => err("bencode 值无效"),
    }
}

/// 字典的一对原始键值切片。
pub type DictSlice<'a> = (&'a [u8], &'a [u8]);

/// `_bencoded_dictionary`：字典直属键值的原始切片（整段必须恰好是一个合法字典）。
pub fn dictionary_slices(content: &[u8]) -> Result<Vec<DictSlice<'_>>, BencodeError> {
    if !content.starts_with(b"d") || value_end(content, 0)? != content.len() {
        return err("bencode 字典无效");
    }
    let mut out: Vec<(&[u8], &[u8])> = Vec::new();
    let mut offset = 1;
    while content.get(offset) != Some(&b'e') {
        if !content.get(offset).is_some_and(u8::is_ascii_digit) {
            return err("bencode 字典键无效");
        }
        let separator = find_from(content, b':', offset)?;
        let key_end = value_end(content, offset)?;
        let key = &content[separator + 1..key_end];
        let value_end = value_end(content, key_end)?;
        if out.iter().any(|(k, _)| *k == key) {
            return err("bencode 字典键重复");
        }
        out.push((key, &content[key_end..value_end]));
        offset = value_end;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lenient_reads_truncated_values() {
        assert!(
            matches!(decode_lenient(b"i12").unwrap(), Decoded::One(PyVal::Int(v)) if v == "12")
        );
        assert!(
            matches!(decode_lenient(b"i007e").unwrap(), Decoded::One(PyVal::Int(v)) if v == "7")
        );
        assert!(
            matches!(decode_lenient(b"5:ab").unwrap(), Decoded::One(PyVal::Str(v)) if v == "ab")
        );
        assert!(matches!(
            decode_lenient(b"").unwrap(),
            Decoded::Stack { empty: true }
        ));
        assert!(decode_lenient(b"e").is_err());
        assert!(decode_lenient(b"x").is_err());
        let Decoded::One(PyVal::Dict(items)) = decode_lenient(b"d1:bi1e1:ai2e1:bi3ee").unwrap()
        else {
            panic!("dict");
        };
        assert_eq!(items.len(), 2);
        assert_eq!(items[1], (PyVal::Str("b".into()), PyVal::Int("3".into())));
        assert!(decode_lenient(b"di1e1:a1:bi2ee").is_err());
    }

    #[test]
    fn strict_scanner() {
        assert_eq!(value_end(b"i-12e", 0).unwrap(), 5);
        assert!(value_end(b"i-0e", 0).is_err());
        assert!(value_end(b"i01e", 0).is_err());
        assert!(value_end(b"d1:ai1e1:ai2ee", 0).is_err());
        assert!(value_end(b"5:abc", 0).is_err());
        assert_eq!(
            dictionary_slices(b"d1:ai1ee").unwrap(),
            vec![(&b"a"[..], &b"i1e"[..])]
        );
        let deep = format!("{}{}", "l".repeat(2000), "e".repeat(2000));
        assert!(value_end(deep.as_bytes(), 0).is_err());
    }

    #[test]
    fn huge_string_length_is_an_error() {
        let text = format!("{}:a", usize::MAX);
        assert!(value_end(text.as_bytes(), 0).is_err());
    }
}
