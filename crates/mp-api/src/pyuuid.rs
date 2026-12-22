//! `UUID` 参数的解析，接受的写法与错误文案同 pydantic（Rust `uuid` 库）：32 位十六进制、带连字符、花括号或
//! `urn:uuid:` 前缀。

use crate::response::ValidationIssue;

const GROUPS: [usize; 5] = [8, 4, 4, 4, 12];

/// 规范化成小写、带连字符的写法。
pub(crate) fn parse(location: &[&str], raw: &str) -> Result<String, ValidationIssue> {
    normalize(raw).map_err(|reason| {
        ValidationIssue::new(
            location,
            format!("Input should be a valid UUID, {reason}"),
            "uuid_parsing",
        )
    })
}

fn normalize(raw: &str) -> Result<String, String> {
    let braced = raw
        .strip_prefix('{')
        .and_then(|inner| inner.strip_suffix('}'));
    let urn = raw.strip_prefix("urn:uuid:");
    let (inner, offset) = match (braced, urn) {
        (Some(inner), _) => (inner, 1),
        (None, Some(inner)) => (inner, 9),
        (None, None) => (raw, 0),
    };
    if let Some((index, found)) = inner
        .char_indices()
        .find(|(_, c)| !c.is_ascii_hexdigit() && *c != '-')
    {
        return Err(format!(
            "invalid character: found `{found}` at {}",
            index + offset + 1
        ));
    }
    let groups: Vec<&str> = inner.split('-').collect();
    if groups.len() == 1 && offset == 0 {
        if inner.len() != 32 {
            return Err(format!(
                "invalid length: expected length 32 for simple format, found {}",
                inner.len()
            ));
        }
        let at = [0, 8, 12, 16, 20, 32];
        let parts: Vec<&str> = at.windows(2).map(|w| &inner[w[0]..w[1]]).collect();
        return Ok(parts.join("-").to_lowercase());
    }
    if groups.len() != GROUPS.len() {
        return Err(format!(
            "invalid group count: expected 5, found {}",
            groups.len()
        ));
    }
    for (index, (group, expected)) in groups.iter().zip(GROUPS).enumerate() {
        if group.len() != expected {
            return Err(format!(
                "invalid group length in group {index}: expected {expected}, found {}",
                group.len()
            ));
        }
    }
    Ok(inner.to_lowercase())
}
