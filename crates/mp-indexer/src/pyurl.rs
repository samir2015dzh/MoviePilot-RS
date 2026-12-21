//! Python 标准库 URL 与字符串格式化工具的对等实现。
//!
//! 搜索地址构造逐字节对齐 Python `SiteSpider` 用到的 `urllib.parse`（`quote`、`quote_plus`、
//! `unquote_plus`、`urlsplit`、`urlunsplit`、`urljoin`、`parse_qs`、`urlencode(doseq=True)`）
//! 与 `str.format(**kwargs)` 的命名占位符子集。只覆盖 http/https 这类分层地址。

use std::fmt::Write as _;

use thiserror::Error;

/// `str.format` 失败，对应 Python 抛出的异常类型。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum FormatError {
    /// 占位符名不在参数里（Python `KeyError`）。
    #[error("KeyError: '{0}'")]
    MissingKey(String),
    /// 位置占位符 `{}`/`{0}` 没有位置参数（Python `IndexError`）。
    #[error("IndexError: Replacement index out of range")]
    Positional,
    /// 花括号不配对或占位符写法不受支持（Python `ValueError`）。
    #[error("ValueError: {0}")]
    Invalid(String),
}

/// Python `str.format(**values)`：支持 `{name}` 与 `{{`/`}}` 转义；带格式说明或转换的占位符报错。
pub fn py_format(template: &str, values: &[(&str, &str)]) -> Result<String, FormatError> {
    let mut out = String::with_capacity(template.len());
    let mut chars = template.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '{' => {
                if chars.peek() == Some(&'{') {
                    chars.next();
                    out.push('{');
                    continue;
                }
                let mut field = String::new();
                let mut closed = false;
                for inner in chars.by_ref() {
                    if inner == '}' {
                        closed = true;
                        break;
                    }
                    field.push(inner);
                }
                if !closed {
                    return Err(FormatError::Invalid(
                        "expected '}' before end of string".into(),
                    ));
                }
                if field.is_empty() || field.chars().all(|c| c.is_ascii_digit()) {
                    return Err(FormatError::Positional);
                }
                if field.contains([':', '!', '[', '.']) {
                    return Err(FormatError::Invalid(format!(
                        "unsupported replacement field {{{field}}}"
                    )));
                }
                let value = values
                    .iter()
                    .find(|(key, _)| *key == field)
                    .map(|(_, value)| *value)
                    .ok_or(FormatError::MissingKey(field))?;
                out.push_str(value);
            }
            '}' => {
                if chars.peek() == Some(&'}') {
                    chars.next();
                    out.push('}');
                } else {
                    return Err(FormatError::Invalid(
                        "Single '}' encountered in format string".into(),
                    ));
                }
            }
            _ => out.push(ch),
        }
    }
    Ok(out)
}

/// `urllib.parse` 始终不转义的字符：字母数字与 `_.-~`。
fn always_safe(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-' | b'~')
}

fn percent_encode(text: &str, safe: &[u8], plus_for_space: bool) -> String {
    let mut out = String::with_capacity(text.len());
    for &byte in text.as_bytes() {
        if always_safe(byte) || safe.contains(&byte) {
            out.push(byte as char);
        } else if plus_for_space && byte == b' ' {
            out.push('+');
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// Python `quote(text)`（默认 `safe='/'`）。
#[must_use]
pub fn quote(text: &str) -> String {
    percent_encode(text, b"/", false)
}

/// Python `quote_plus(text)`（`safe=''`，空格写成 `+`）。
#[must_use]
pub fn quote_plus(text: &str) -> String {
    percent_encode(text, b"", true)
}

/// Python `unquote_plus(text)`：`+` 还原为空格，`%XX` 按 UTF-8 解码，非法序列用替换字符。
#[must_use]
pub fn unquote_plus(text: &str) -> String {
    let replaced = text.replace('+', " ");
    let bytes = replaced.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let high = (bytes[index + 1] as char).to_digit(16);
            let low = (bytes[index + 2] as char).to_digit(16);
            if let (Some(high), Some(low)) = (high, low) {
                out.push(u8::try_from(high * 16 + low).unwrap_or_default());
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `urlsplit` 的五个部分。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SplitUrl {
    /// 协议（小写）。
    pub scheme: String,
    /// 网络位置。
    pub netloc: String,
    /// 路径。
    pub path: String,
    /// 查询串（不含 `?`）。
    pub query: String,
    /// 片段（不含 `#`）。
    pub fragment: String,
}

fn scheme_end(url: &str) -> Option<usize> {
    let index = url.find(':')?;
    let candidate = &url[..index];
    let mut chars = candidate.chars();
    let first = chars.next()?;
    if !first.is_ascii_alphabetic() {
        return None;
    }
    chars
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        .then_some(index)
}

/// Python `urlsplit(url)`。
#[must_use]
pub fn urlsplit(url: &str) -> SplitUrl {
    let mut parts = SplitUrl::default();
    let mut rest = url;
    if let Some(index) = scheme_end(url) {
        parts.scheme = url[..index].to_ascii_lowercase();
        rest = &url[index + 1..];
    }
    if let Some(after) = rest.strip_prefix("//") {
        let end = after.find(['/', '?', '#']).unwrap_or(after.len());
        parts.netloc = after[..end].to_string();
        rest = &after[end..];
    }
    if let Some((before, fragment)) = rest.split_once('#') {
        parts.fragment = fragment.to_string();
        rest = before;
    }
    if let Some((before, query)) = rest.split_once('?') {
        parts.query = query.to_string();
        rest = before;
    }
    parts.path = rest.to_string();
    parts
}

/// Python `urlunsplit(parts)`（http/https 使用网络位置）。
#[must_use]
pub fn urlunsplit(parts: &SplitUrl) -> String {
    let mut url = parts.path.clone();
    let uses_netloc = matches!(
        parts.scheme.as_str(),
        "" | "http" | "https" | "ftp" | "ws" | "wss" | "file"
    );
    if !parts.netloc.is_empty()
        || (!parts.scheme.is_empty() && uses_netloc && !url.starts_with("//"))
    {
        if !url.is_empty() && !url.starts_with('/') {
            url.insert(0, '/');
        }
        url = format!("//{}{url}", parts.netloc);
    }
    if !parts.scheme.is_empty() {
        url = format!("{}:{url}", parts.scheme);
    }
    if !parts.query.is_empty() {
        url.push('?');
        url.push_str(&parts.query);
    }
    if !parts.fragment.is_empty() {
        url.push('#');
        url.push_str(&parts.fragment);
    }
    url
}

/// Python `urljoin(base, url)`（分层协议的相对解析）。
#[must_use]
pub fn urljoin(base: &str, url: &str) -> String {
    if base.is_empty() {
        return url.to_string();
    }
    if url.is_empty() {
        return base.to_string();
    }
    let base_parts = urlsplit(base);
    let mut parts = urlsplit(url);
    if parts.scheme.is_empty() {
        parts.scheme.clone_from(&base_parts.scheme);
    }
    let relative = matches!(
        parts.scheme.as_str(),
        "" | "http" | "https" | "ftp" | "ws" | "wss" | "file"
    );
    if parts.scheme != base_parts.scheme || !relative {
        return url.to_string();
    }
    if !parts.netloc.is_empty() {
        return urlunsplit(&parts);
    }
    parts.netloc.clone_from(&base_parts.netloc);
    if parts.path.is_empty() {
        parts.path.clone_from(&base_parts.path);
        if parts.query.is_empty() {
            parts.query.clone_from(&base_parts.query);
        }
        return urlunsplit(&parts);
    }
    let mut base_segments: Vec<&str> = base_parts.path.split('/').collect();
    if base_segments.last().is_some_and(|last| !last.is_empty()) {
        base_segments.pop();
    }
    let segments: Vec<&str> = if parts.path.starts_with('/') {
        parts.path.split('/').collect()
    } else {
        let mut joined = base_segments;
        joined.extend(parts.path.split('/'));
        let last = joined.len().saturating_sub(1);
        joined
            .iter()
            .enumerate()
            .filter(|(index, segment)| *index == 0 || *index == last || !segment.is_empty())
            .map(|(_, segment)| *segment)
            .collect()
    };
    let mut resolved: Vec<&str> = Vec::new();
    for segment in &segments {
        match *segment {
            ".." => {
                resolved.pop();
            }
            "." => {}
            other => resolved.push(other),
        }
    }
    if matches!(segments.last(), Some(&".." | &".")) {
        resolved.push("");
    }
    let path = resolved.join("/");
    parts.path = if path.is_empty() {
        "/".to_string()
    } else {
        path
    };
    urlunsplit(&parts)
}

/// 查询参数值：单值或 `doseq=True` 展开的多值。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueryValue {
    /// 单个值（Python `str(value)`）。
    One(String),
    /// 序列值，每项一个参数。
    Many(Vec<String>),
}

/// 保持插入顺序、同名覆盖保留原位置的查询参数表（Python `dict` 语义）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QueryMap {
    entries: Vec<(String, QueryValue)>,
}

impl QueryMap {
    /// 设置参数；已有同名参数时原位替换。
    pub fn insert(&mut self, key: impl Into<String>, value: QueryValue) {
        let key = key.into();
        if let Some(entry) = self.entries.iter_mut().find(|(name, _)| *name == key) {
            entry.1 = value;
        } else {
            self.entries.push((key, value));
        }
    }

    /// 读取参数。
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&QueryValue> {
        self.entries
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value)
    }

    /// 读取可变参数。
    pub fn get_mut(&mut self, key: &str) -> Option<&mut QueryValue> {
        self.entries
            .iter_mut()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value)
    }

    /// 删除参数。
    pub fn remove(&mut self, key: &str) {
        self.entries.retain(|(name, _)| name != key);
    }

    /// 按插入顺序遍历。
    pub fn iter(&self) -> impl Iterator<Item = (&str, &QueryValue)> {
        self.entries
            .iter()
            .map(|(key, value)| (key.as_str(), value))
    }
}

/// Python `parse_qs(query)`：丢弃空值与没有 `=` 的片段，同名参数合并为列表。
#[must_use]
pub fn parse_qs(query: &str) -> QueryMap {
    let mut map = QueryMap::default();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let Some((key, value)) = pair.split_once('=') else {
            continue;
        };
        if value.is_empty() {
            continue;
        }
        let key = unquote_plus(key);
        let value = unquote_plus(value);
        match map.get_mut(&key) {
            Some(QueryValue::Many(values)) => values.push(value),
            Some(QueryValue::One(_)) => {}
            None => map.insert(key, QueryValue::Many(vec![value])),
        }
    }
    map
}

/// Python `urlencode(query, doseq=True)`。
#[must_use]
pub fn urlencode(query: &QueryMap) -> String {
    let mut parts = Vec::new();
    for (key, value) in query.iter() {
        let key = quote_plus(key);
        match value {
            QueryValue::One(value) => parts.push(format!("{key}={}", quote_plus(value))),
            QueryValue::Many(values) => {
                for value in values {
                    parts.push(format!("{key}={}", quote_plus(value)));
                }
            }
        }
    }
    parts.join("&")
}

/// Python `UrlUtils.standardize_base_url`：补末尾斜杠与 `http://`，空值原样返回。
#[must_use]
pub fn standardize_base_url(host: &str) -> String {
    if host.is_empty() {
        return String::new();
    }
    let mut value = host.to_string();
    if !value.ends_with('/') {
        value.push('/');
    }
    if !value.starts_with("http://") && !value.starts_with("https://") {
        value.insert_str(0, "http://");
    }
    value
}

/// Python `UrlUtils.combine_url(host, path, query)`。
#[must_use]
pub fn combine_url(host: &str, path: &str, query: &QueryMap) -> String {
    let host = standardize_base_url(host);
    let joined = urljoin(&host, path);
    let mut parts = urlsplit(&joined);
    let mut params = parse_qs(&parts.query);
    for (key, value) in query.iter() {
        params.insert(key, value.clone());
    }
    parts.query = urlencode(&params);
    urlunsplit(&parts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_named_and_escaped() {
        assert_eq!(
            py_format("q={keyword}&j={{x}}", &[("keyword", "a")]).unwrap(),
            "q=a&j={x}"
        );
        assert_eq!(
            py_format("{user}", &[("keyword", "a")]),
            Err(FormatError::MissingKey("user".into()))
        );
        assert_eq!(py_format("{}", &[]), Err(FormatError::Positional));
        assert!(py_format("a}b", &[]).is_err());
    }

    #[test]
    fn quoting_matches_python() {
        assert_eq!(quote("名字 a+b/c~d"), "%E5%90%8D%E5%AD%97%20a%2Bb/c~d");
        assert_eq!(quote_plus("a b&c/d"), "a+b%26c%2Fd");
        assert_eq!(unquote_plus("a+b%26%E5%90%8D%zz"), "a b&名%zz");
    }

    #[test]
    fn join_and_combine() {
        assert_eq!(urljoin("https://h/", "/api/x?a=1"), "https://h/api/x?a=1");
        assert_eq!(urljoin("https://h/a/", "b/../c"), "https://h/a/c");
        assert_eq!(urljoin("", "torrents.php?a=1"), "torrents.php?a=1");
        let mut query = QueryMap::default();
        query.insert("page", QueryValue::One("1".into()));
        query.insert("search", QueryValue::One("x y".into()));
        assert_eq!(
            combine_url("https://h", "t.php?existing=1&page=9&blank=", &query),
            "https://h/t.php?existing=1&page=1&search=x+y"
        );
    }
}
