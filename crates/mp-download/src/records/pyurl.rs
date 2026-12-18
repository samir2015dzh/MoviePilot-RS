//! Python `urllib.parse.urlparse` 与 `parse_qs` 中资源键用到的部分（CPython 3.14 的行为）。

/// `urlparse` 的结果中资源键读取的三项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedUrl {
    /// 主机部分（`netloc`）。
    pub netloc: String,
    /// 路径（不含 `;params`）。
    pub path: String,
    /// 查询串。
    pub query: String,
}

/// WHATWG C0 控制字符与空格（`_WHATWG_C0_CONTROL_OR_SPACE`）。
fn is_c0_or_space(c: char) -> bool {
    c <= ' '
}

fn is_scheme_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')
}

/// 使用 `;params` 拆分的协议（`uses_params`）。
const USES_PARAMS: &[&str] = &[
    "", "ftp", "hdl", "prospero", "http", "imap", "https", "shttp", "rtsp", "rtsps", "rtspu",
    "sip", "sips", "mms", "sftp", "tel",
];

/// `urlparse(url)`；主机名方括号不配对时 Python 抛 `ValueError`，这里返回 `None`。
pub(crate) fn urlparse(raw: &str) -> Option<ParsedUrl> {
    let cleaned: String = raw
        .trim_start_matches(is_c0_or_space)
        .chars()
        .filter(|c| !matches!(c, '\t' | '\r' | '\n'))
        .collect();
    let mut url = cleaned.as_str();
    let mut scheme = String::new();
    if let Some(index) = url.find(':')
        && index > 0
    {
        let first = url.chars().next().unwrap_or(' ');
        if first.is_ascii_alphabetic() && url[..index].chars().all(is_scheme_char) {
            scheme = url[..index].to_ascii_lowercase();
            url = &url[index + 1..];
        }
    }
    let mut netloc = "";
    if let Some(rest) = url.strip_prefix("//") {
        let delim = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        netloc = &rest[..delim];
        url = &rest[delim..];
        if netloc.contains('[') != netloc.contains(']') {
            return None;
        }
    }
    if let Some((before, _)) = url.split_once('#') {
        url = before;
    }
    let mut query = "";
    if let Some((before, after)) = url.split_once('?') {
        query = after;
        url = before;
    }
    let path = if USES_PARAMS.contains(&scheme.as_str()) && url.contains(';') {
        split_params(url)
    } else {
        url
    };
    Some(ParsedUrl {
        netloc: netloc.to_owned(),
        path: path.to_owned(),
        query: query.to_owned(),
    })
}

/// `_splitparams` 的路径部分：最后一段里的第一个 `;` 之前。
fn split_params(url: &str) -> &str {
    let index = if let Some(slash) = url.rfind('/') {
        match url[slash..].find(';') {
            Some(offset) => slash + offset,
            None => return url,
        }
    } else {
        url.find(';').unwrap_or(url.len())
    };
    &url[..index]
}

/// `parse_qs(query).get(name)[0]`：取参数第一次出现的非空值（空值与无 `=` 的项被丢弃）。
pub(crate) fn first_query_value(query: &str, name: &str) -> Option<String> {
    for item in query.split('&') {
        if item.is_empty() {
            continue;
        }
        let Some((key, value)) = item.split_once('=') else {
            continue;
        };
        if value.is_empty() {
            continue;
        }
        if unquote_plus(key) == name {
            return Some(unquote_plus(value));
        }
    }
    None
}

/// `unquote_plus`：`+` 视为空格，再按 UTF-8（错误替换）解开百分号转义；只在 ASCII 段内解码。
fn unquote_plus(text: &str) -> String {
    let text = text.replace('+', " ");
    if !text.contains('%') {
        return text;
    }
    let mut out = String::with_capacity(text.len());
    let mut ascii_run = String::new();
    for c in text.chars() {
        if c.is_ascii() {
            ascii_run.push(c);
        } else {
            if !ascii_run.is_empty() {
                out.push_str(&decode_ascii_run(&ascii_run));
                ascii_run.clear();
            }
            out.push(c);
        }
    }
    if !ascii_run.is_empty() {
        out.push_str(&decode_ascii_run(&ascii_run));
    }
    out
}

fn decode_ascii_run(run: &str) -> String {
    let bytes = run.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let (Some(high), Some(low)) =
                (hex_value(bytes[index + 1]), hex_value(bytes[index + 2]))
        {
            decoded.push(high * 16 + low);
            index += 3;
            continue;
        }
        decoded.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    char::from(byte)
        .to_digit(16)
        .and_then(|value| u8::try_from(value).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_like_python() {
        let parsed = urlparse("https://pt.example.org/details.php;x=1?id=12&hit=1#top").unwrap();
        assert_eq!(parsed.netloc, "pt.example.org");
        assert_eq!(parsed.path, "/details.php");
        assert_eq!(parsed.query, "id=12&hit=1");
        assert_eq!(
            first_query_value(&parsed.query, "id").as_deref(),
            Some("12")
        );
        assert!(urlparse("http://[::1/x").is_none());
        let bare = urlparse("magnet:?xt=urn:btih:abc").unwrap();
        assert_eq!(bare.netloc, "");
        assert_eq!(bare.path, "");
    }

    #[test]
    fn query_values_like_parse_qs() {
        assert_eq!(first_query_value("id=&id=7", "id").as_deref(), Some("7"));
        assert_eq!(
            first_query_value("id&id=a+b%20c", "id").as_deref(),
            Some("a b c")
        );
        assert_eq!(
            first_query_value("i%64=%E4%B8%AD%zz", "id").as_deref(),
            Some("中%zz")
        );
        assert_eq!(
            first_query_value("id=%E4%B8", "id").as_deref(),
            Some("\u{fffd}")
        );
    }
}
