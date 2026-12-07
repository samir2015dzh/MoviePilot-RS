//! 与 `py_webauthn` 使用的 cbor2 对齐的 CBOR 解码与重新编码。
//!
//! `py_webauthn` 解析认证器数据时先 `cbor2.loads` 取出凭证公钥（忽略其后的字节），再用
//! `cbor2.dumps` 重新编码，以重新编码后的长度推进指针，并把重新编码的字节作为保存的公钥。
//! 这里按 cbor2 默认规则重新编码：整数取最短形式、浮点数一律双精度（NaN/无穷为半精度）、
//! 映射保持首次出现的位置并取最后一次的值（Python dict 语义），未知标签原样保留。

use ciborium::value::{Integer, Value};

/// 解码 `data` 开头的一个 CBOR 数据项（cbor2 `loads` 不检查尾随字节），并按 Python dict 语义去重映射键。
#[must_use]
pub fn parse(data: &[u8]) -> Option<Value> {
    let value: Value = ciborium::de::from_reader(data).ok()?;
    Some(dedupe(value))
}

fn dedupe(value: Value) -> Value {
    match value {
        Value::Map(entries) => {
            let mut out: Vec<(Value, Value)> = Vec::with_capacity(entries.len());
            for (key, val) in entries {
                let key = dedupe(key);
                let val = dedupe(val);
                if let Some(slot) = out.iter_mut().find(|(k, _)| *k == key) {
                    slot.1 = val;
                } else {
                    out.push((key, val));
                }
            }
            Value::Map(out)
        }
        Value::Array(items) => Value::Array(items.into_iter().map(dedupe).collect()),
        Value::Tag(tag, inner) => Value::Tag(tag, Box::new(dedupe(*inner))),
        other => other,
    }
}

/// 按 cbor2 `dumps` 的默认规则编码。
#[must_use]
pub fn encode(value: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    write(&mut out, value);
    out
}

fn header(out: &mut Vec<u8>, major: u8, n: u64) {
    let m = major << 5;
    #[allow(clippy::cast_possible_truncation)]
    match n {
        0..=23 => out.push(m | n as u8),
        24..=0xff => out.extend([m | 0x18, n as u8]),
        0x100..=0xffff => {
            out.push(m | 0x19);
            out.extend((n as u16).to_be_bytes());
        }
        0x1_0000..=0xffff_ffff => {
            out.push(m | 0x1a);
            out.extend((n as u32).to_be_bytes());
        }
        _ => {
            out.push(m | 0x1b);
            out.extend(n.to_be_bytes());
        }
    }
}

fn write_int(out: &mut Vec<u8>, value: i128) {
    if value >= 0 {
        match u64::try_from(value) {
            Ok(n) => header(out, 0, n),
            Err(_) => write_bignum(out, 2, value.unsigned_abs()),
        }
    } else {
        let n = (-1 - value).unsigned_abs();
        match u64::try_from(n) {
            Ok(n) => header(out, 1, n),
            Err(_) => write_bignum(out, 3, n),
        }
    }
}

fn write_bignum(out: &mut Vec<u8>, tag: u64, magnitude: u128) {
    header(out, 6, tag);
    let bytes = magnitude.to_be_bytes();
    let start = bytes.iter().position(|b| *b != 0).unwrap_or(bytes.len());
    header(out, 2, bytes.len().saturating_sub(start) as u64);
    out.extend(&bytes[start..]);
}

fn write(out: &mut Vec<u8>, value: &Value) {
    match value {
        Value::Integer(i) => write_int(out, i128::from(*i)),
        Value::Bytes(bytes) => {
            header(out, 2, bytes.len() as u64);
            out.extend(bytes);
        }
        Value::Text(text) => {
            header(out, 3, text.len() as u64);
            out.extend(text.as_bytes());
        }
        Value::Array(items) => {
            header(out, 4, items.len() as u64);
            for item in items {
                write(out, item);
            }
        }
        Value::Map(entries) => {
            header(out, 5, entries.len() as u64);
            for (key, val) in entries {
                write(out, key);
                write(out, val);
            }
        }
        Value::Tag(tag, inner) => {
            header(out, 6, *tag);
            write(out, inner);
        }
        Value::Bool(b) => out.push(if *b { 0xf5 } else { 0xf4 }),
        Value::Float(f) => {
            if f.is_nan() {
                out.extend([0xf9, 0x7e, 0x00]);
            } else if f.is_infinite() {
                out.extend(if *f > 0.0 {
                    [0xf9, 0x7c, 0x00]
                } else {
                    [0xf9, 0xfc, 0x00]
                });
            } else {
                out.push(0xfb);
                out.extend(f.to_be_bytes());
            }
        }
        // ciborium 把 null 与 undefined 都解码为 Null；cbor2 分别编码为 0xf6/0xf7，这里统一按 null。
        _ => out.push(0xf6),
    }
}

/// 在（已去重的）映射中按整数键取值。
#[must_use]
pub fn map_get_int(entries: &[(Value, Value)], key: i64) -> Option<&Value> {
    entries
        .iter()
        .find(|(k, _)| matches!(k, Value::Integer(i) if i128::from(*i) == i128::from(key)))
        .map(|(_, v)| v)
}

/// 在（已去重的）映射中按文本键取值。
#[must_use]
pub fn map_get_text<'a>(entries: &'a [(Value, Value)], key: &str) -> Option<&'a Value> {
    entries
        .iter()
        .find(|(k, _)| matches!(k, Value::Text(t) if t == key))
        .map(|(_, v)| v)
}

/// 整数值（Python `int`）。
#[must_use]
pub fn as_int(value: &Value) -> Option<i128> {
    match value {
        Value::Integer(i) => Some(i128::from(*i)),
        _ => None,
    }
}

/// Python 真值判断（`not value` 的反面）。
#[must_use]
pub fn truthy(value: &Value) -> bool {
    match value {
        Value::Integer(i) => i128::from(*i) != 0,
        Value::Bytes(b) => !b.is_empty(),
        Value::Text(t) => !t.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Map(m) => !m.is_empty(),
        Value::Bool(b) => *b,
        Value::Float(f) => *f != 0.0,
        Value::Tag(..) => true,
        _ => false,
    }
}

/// 构造整数值（测试用）。
#[must_use]
pub fn int(value: i64) -> Value {
    Value::Integer(Integer::from(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reencodes_like_cbor2() {
        // 非最短整数编码被规整、尾随字节被忽略。
        let value = parse(&[0x18, 0x01, 0xff]).unwrap();
        assert_eq!(encode(&value), [0x01]);
        // 重复键：保留首个位置、取最后的值。
        let value = parse(&[0xa2, 0x01, 0x02, 0x01, 0x03]).unwrap();
        assert_eq!(encode(&value), [0xa1, 0x01, 0x03]);
        // 半精度浮点按双精度重新编码。
        let value = parse(&[0xf9, 0x3e, 0x00]).unwrap();
        assert_eq!(encode(&value), [0xfb, 0x3f, 0xf8, 0, 0, 0, 0, 0, 0]);
        assert!(parse(&[]).is_none());
    }
}
