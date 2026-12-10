//! requests 的请求体编码：`data=` 表单（`urlencode(..., doseq=True)`，`quote_plus`）与带文件的
//! `multipart/form-data`（urllib3 `encode_multipart_formdata`），逐字节一致。

use std::fmt::Write as _;

use serde_json::Value;

use crate::pyfmt::py_str;

/// 表单字段：`None` 表示 Python 值为 `None`（不发送），否则为展开后的若干文本值。
pub type FormField = (String, Option<Vec<String>>);

/// 普通 `data=` 值按 requests 规则展开：字符串与非可迭代值为单个值，列表逐项（跳过 `None`），
/// 字典取键；`None` 不发送。
#[must_use]
pub fn plain_values(value: &Value) -> Option<Vec<String>> {
    match value {
        Value::Null => None,
        Value::Array(items) => Some(
            items
                .iter()
                .filter(|item| !item.is_null())
                .map(py_str)
                .collect(),
        ),
        Value::Object(map) => Some(map.keys().cloned().collect()),
        other => Some(vec![py_str(other)]),
    }
}

/// `torrents_add` 用 `(None, value)` 元组包装的值：`None` 时不产生字段，否则为 `str(value)`。
#[must_use]
pub fn wrapped_values(value: &Value) -> Option<Vec<String>> {
    Some(match value {
        Value::Null => Vec::new(),
        other => vec![py_str(other)],
    })
}

/// 普通字段。
#[must_use]
pub fn field(name: &str, value: &Value) -> FormField {
    (name.to_owned(), plain_values(value))
}

/// 文本字段。
#[must_use]
pub fn text(name: &str, value: impl Into<String>) -> FormField {
    (name.to_owned(), Some(vec![value.into()]))
}

/// 可选文本字段（`None` 不发送）。
#[must_use]
pub fn opt_text(name: &str, value: Option<impl Into<String>>) -> FormField {
    (name.to_owned(), value.map(|v| vec![v.into()]))
}

/// `Request._list2string`：非字符串的可迭代值按 `str` 连接，其他值原样返回。
#[must_use]
pub fn list2string(value: &Value, delimiter: &str) -> Value {
    match value {
        Value::Array(items) => {
            Value::String(items.iter().map(py_str).collect::<Vec<_>>().join(delimiter))
        }
        Value::Object(map) => {
            Value::String(map.keys().cloned().collect::<Vec<_>>().join(delimiter))
        }
        other => other.clone(),
    }
}

/// `urllib.parse.quote_plus`（`safe=""`，UTF-8）。
#[must_use]
pub fn quote_plus(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' => {
                out.push(char::from(byte));
            }
            b' ' => out.push('+'),
            other => {
                let _ = write!(out, "%{other:02X}");
            }
        }
    }
    out
}

/// 展开后的（名称, 值）对。
fn flatten(fields: &[FormField]) -> Vec<(&str, &str)> {
    fields
        .iter()
        .filter_map(|(name, values)| values.as_ref().map(|values| (name, values)))
        .flat_map(|(name, values)| values.iter().map(move |v| (name.as_str(), v.as_str())))
        .collect()
}

/// `application/x-www-form-urlencoded` 正文。
#[must_use]
pub fn urlencode(fields: &[FormField]) -> String {
    flatten(fields)
        .into_iter()
        .map(|(name, value)| format!("{}={}", quote_plus(name), quote_plus(value)))
        .collect::<Vec<_>>()
        .join("&")
}

/// 是否有非 `None` 的字段（`QbittorrentSession` 的 `is_data`）。
#[must_use]
pub fn has_data(fields: &[FormField]) -> bool {
    fields.iter().any(|(_, values)| values.is_some())
}

/// 随机分隔符（`binascii.hexlify(os.urandom(16))`）。
#[must_use]
pub fn new_boundary() -> String {
    let mut bytes = [0_u8; 16];
    // 取随机数失败时退化为固定值：只影响分隔符的唯一性，正文中的文件内容不会与之冲突的概率仍极高
    if getrandom::fill(&mut bytes).is_err() {
        bytes = *b"mp-downloader-qb";
    }
    bytes.iter().fold(String::with_capacity(32), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

/// urllib3 `format_multipart_header_param`。
fn header_param(name: &str, value: &str) -> String {
    let escaped = value
        .replace('\n', "%0A")
        .replace('\r', "%0D")
        .replace('"', "%22");
    format!("{name}=\"{escaped}\"")
}

/// `multipart/form-data` 正文：先表单字段，后文件（文件名与字段名相同，无 `Content-Type`）。
#[must_use]
pub fn multipart(fields: &[FormField], files: &[(String, Vec<u8>)], boundary: &str) -> Vec<u8> {
    let mut body = Vec::new();
    for (name, value) in flatten(fields) {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            format!(
                "Content-Disposition: form-data; {}\r\n\r\n",
                header_param("name", name)
            )
            .as_bytes(),
        );
        body.extend_from_slice(value.as_bytes());
        body.extend_from_slice(b"\r\n");
    }
    for (name, data) in files {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            format!(
                "Content-Disposition: form-data; {}; {}\r\n\r\n",
                header_param("name", name),
                header_param("filename", name)
            )
            .as_bytes(),
        );
        body.extend_from_slice(data);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    body
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn urlencode_matches_requests() {
        let fields = vec![
            text("urls", "magnet:?xt=urn:btih:2&dn=Movie Title"),
            (String::from("skip"), None),
            field("seq", &json!(false)),
            field("ids", &json!([1, null, "a"])),
            text("path", "/媒体/x~y"),
        ];
        assert_eq!(
            urlencode(&fields),
            "urls=magnet%3A%3Fxt%3Durn%3Abtih%3A2%26dn%3DMovie+Title&seq=False&ids=1&ids=a&path=%2F%E5%AA%92%E4%BD%93%2Fx~y"
        );
        assert!(has_data(&fields));
        assert!(!has_data(&[(String::from("a"), None)]));
    }

    #[test]
    fn list2string_joins_iterables() {
        assert_eq!(list2string(&json!(["a", 1]), "|"), json!("a|1"));
        assert_eq!(list2string(&json!("a|b"), "|"), json!("a|b"));
        assert_eq!(list2string(&json!(5), "|"), json!(5));
    }
}
