//! Telegram 文本格式：解析模式、转义、标题/链接、HTML 与纯文本分块、内联键盘。

use std::fmt::Write as _;

use serde_json::{Value, json};

use crate::py;

/// `MarkdownV2`。
pub const PARSE_MODE_MARKDOWN: &str = "MarkdownV2";
/// HTML。
pub const PARSE_MODE_HTML: &str = "HTML";
/// 纯文本（不带 `parse_mode`）。
pub const PARSE_MODE_PLAIN: &str = "";

/// Markdown 转换（Python `telegramify_markdown`）。
///
/// `standardize` 把通用 Markdown 转成 Telegram `MarkdownV2`；`telegramify` 把超长 Markdown
/// 拆成可逐条发送的 `MarkdownV2` 文本。完整转换器尚未迁移（见 crate 文档“延后事项”），
/// 默认实现 [`EscapeMarkdown`] 只做 `MarkdownV2` 特殊字符转义。
pub trait MarkdownRenderer: Send + Sync {
    /// `standardize(text)`。
    fn standardize(&self, text: &str) -> String;

    /// `telegramify(text)` 中的文本块（默认：整体 `standardize` 后按 4096 字符切分）。
    fn telegramify(&self, text: &str) -> Vec<String> {
        split_plain_text(&self.standardize(text), 4096)
    }
}

/// 只转义 `MarkdownV2` 特殊字符的降级实现。
#[derive(Debug, Clone, Copy, Default)]
pub struct EscapeMarkdown;

impl MarkdownRenderer for EscapeMarkdown {
    fn standardize(&self, text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        for c in text.chars() {
            if "_*[]()~`>#+-=|{}.!\\".contains(c) {
                out.push('\\');
            }
            out.push(c);
        }
        out
    }
}

/// 通知用到的 Markdown 子集：反斜杠转义、`**粗体**` 与 `[文字](地址)`，其余字符按字面转义。
///
/// 发送时标题先单独转换、包上 `**`，再与正文一起转换一次，已有的转义必须保持不变。斜体、代码、列表与 HTML 标签按
/// 字面显示（Python 会转换它们）。
#[derive(Debug, Clone, Copy, Default)]
pub struct NoticeMarkdown;

impl NoticeMarkdown {
    /// 一行开头的 `**…**`：返回内容与总长度。
    fn bold(text: &str) -> Option<(&str, usize)> {
        let inner = text.strip_prefix("**")?;
        let mut escaped = false;
        for (index, c) in inner.char_indices() {
            if c == '\n' {
                return None;
            }
            if !escaped && c == '*' && inner[index..].starts_with("**") {
                let content = &inner[..index];
                let valid = !content.is_empty() && content.trim() == content;
                return valid.then_some((content, index + 4));
            }
            escaped = c == '\\' && !escaped;
        }
        None
    }

    /// `[文字](http 地址)`：返回文字、地址与总长度；地址里的括号要成对。
    fn link(text: &str) -> Option<(&str, &str, usize)> {
        let (label, rest) = text.strip_prefix('[')?.split_once("](")?;
        let http = rest.starts_with("http://") || rest.starts_with("https://");
        if !http || label.is_empty() || label.contains(['[', ']', '\n']) {
            return None;
        }
        let mut depth = 0_usize;
        for (index, c) in rest.char_indices() {
            match c {
                '(' => depth += 1,
                ')' if depth == 0 => {
                    return Some((label, &rest[..index], label.len() + index + 4));
                }
                ')' => depth -= 1,
                c if c.is_whitespace() => return None,
                _ => {}
            }
        }
        None
    }
}

impl MarkdownRenderer for NoticeMarkdown {
    fn standardize(&self, text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut rest = text;
        while let Some(c) = rest.chars().next() {
            let next = rest[c.len_utf8()..].chars().next();
            if c == '\\'
                && let Some(next) = next.filter(char::is_ascii_punctuation)
            {
                out.push_str(&EscapeMarkdown.standardize(next.encode_utf8(&mut [0; 4])));
                rest = &rest[2..];
            } else if let Some((content, length)) = Self::bold(rest) {
                let _ = write!(out, "*{}*", self.standardize(content));
                rest = &rest[length..];
            } else if let Some((label, url, length)) = Self::link(rest) {
                let url = url.replace('\\', "\\\\").replace(')', "\\)");
                let _ = write!(out, "[{}]({url})", self.standardize(label));
                rest = &rest[length..];
            } else {
                out.push_str(&EscapeMarkdown.standardize(c.encode_utf8(&mut [0; 4])));
                rest = &rest[c.len_utf8()..];
            }
        }
        out
    }
}

/// `_normalize_parse_mode`：`None` 为 MarkdownV2，空白为纯文本，别名不区分大小写，未知值回落 `MarkdownV2`。
#[must_use]
pub fn normalize_parse_mode(parse_mode: Option<&str>) -> &'static str {
    let Some(mode) = parse_mode else {
        return PARSE_MODE_MARKDOWN;
    };
    let normalized = py::strip(mode);
    if normalized.is_empty() {
        return PARSE_MODE_PLAIN;
    }
    match normalized.to_lowercase().as_str() {
        "html" => PARSE_MODE_HTML,
        "plain" | "text" => PARSE_MODE_PLAIN,
        _ => PARSE_MODE_MARKDOWN,
    }
}

/// `html.escape(s, quote=True)`。
#[must_use]
pub fn html_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#x27;")
}

/// `_format_title`。
#[must_use]
pub fn format_title(
    title: Option<&str>,
    parse_mode: &str,
    md: &dyn MarkdownRenderer,
) -> Option<String> {
    let title = title.filter(|t| !t.is_empty())?;
    Some(match parse_mode {
        PARSE_MODE_PLAIN => title.strip_suffix('\n').unwrap_or(title).to_owned(),
        PARSE_MODE_HTML => {
            let escaped = html_escape(title);
            format!("<b>{}</b>", escaped.strip_suffix('\n').unwrap_or(&escaped))
        }
        _ => {
            let standardized = md.standardize(title);
            format!(
                "**{}**",
                standardized.strip_suffix('\n').unwrap_or(&standardized)
            )
        }
    })
}

/// `_format_link`。
#[must_use]
pub fn format_link(label: &str, link: &str, parse_mode: &str) -> String {
    match parse_mode {
        PARSE_MODE_PLAIN => format!("{label}: {link}"),
        PARSE_MODE_HTML => format!(
            "<a href=\"{}\">{}</a>",
            html_escape(link),
            html_escape(label)
        ),
        _ => format!("[{label}]({link})"),
    }
}

/// `_format_italic`。
#[must_use]
pub fn format_italic(text: &str, parse_mode: &str) -> String {
    match parse_mode {
        PARSE_MODE_PLAIN => text.to_owned(),
        PARSE_MODE_HTML => format!("<i>{}</i>", html_escape(text)),
        _ => format!("_{text}_"),
    }
}

/// `_format_detail_link`。
#[must_use]
pub fn format_detail_link(link: &str, parse_mode: &str) -> String {
    format_link("查看详情", link, parse_mode)
}

/// `_prepare_text`：空文本为 `None`；纯文本与 HTML 原样，MarkdownV2 经 `standardize`。
#[must_use]
pub fn prepare_text(
    text: Option<&str>,
    parse_mode: &str,
    md: &dyn MarkdownRenderer,
) -> Option<String> {
    let text = text.filter(|t| !t.is_empty())?;
    Some(match parse_mode {
        PARSE_MODE_PLAIN | PARSE_MODE_HTML => text.to_owned(),
        _ => md.standardize(text),
    })
}

/// `_split_plain_text`：按码点数切分，优先在上限前最后一个换行处断开，去掉块首换行。
#[must_use]
pub fn split_plain_text(text: &str, limit: usize) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    if limit == 0 {
        return vec![text.to_owned()];
    }
    let mut chunks = Vec::new();
    let mut remaining: Vec<char> = text.chars().collect();
    while !remaining.is_empty() {
        if remaining.len() <= limit {
            chunks.push(remaining.iter().collect());
            break;
        }
        let split_at = remaining[..limit]
            .iter()
            .rposition(|c| *c == '\n')
            .filter(|i| *i > 0)
            .unwrap_or(limit);
        chunks.push(remaining[..split_at].iter().collect());
        let rest = &remaining[split_at..];
        let skip = rest.iter().take_while(|c| **c == '\n').count();
        remaining = rest[skip..].to_vec();
    }
    chunks
}

/// `_create_inline_keyboard`：每个按钮取非空白 `url` 或非空 `callback_data`，否则告警忽略。
pub fn inline_keyboard(buttons: &Value) -> Result<Value, String> {
    let mut keyboard = Vec::new();
    for row in buttons.as_array().map_or(&[][..], Vec::as_slice) {
        let mut out_row = Vec::new();
        for button in row.as_array().map_or(&[][..], Vec::as_slice) {
            let url = py::dict_get(button, "url")?;
            let callback = py::dict_get(button, "callback_data")?;
            let text = || {
                py::get(button, "text")
                    .cloned()
                    .ok_or_else(|| "'text'".to_owned())
            };
            if let Some(url) = url
                .and_then(Value::as_str)
                .filter(|u| !py::strip(u).is_empty())
            {
                out_row.push(json!({"text": text()?, "url": url}));
            } else if let Some(data) = callback.and_then(Value::as_str).filter(|d| !d.is_empty()) {
                out_row.push(json!({"text": text()?, "callback_data": data}));
            } else {
                tracing::warn!(target: "mp_notify", "Telegram 按钮缺少有效 URL 或回调数据，已忽略");
            }
        }
        if !out_row.is_empty() {
            keyboard.push(Value::Array(out_row));
        }
    }
    Ok(json!({"inline_keyboard": keyboard}))
}

/// `_create_force_reply_markup`。
#[must_use]
pub fn force_reply_markup() -> Value {
    json!({"force_reply": true, "selective": true, "input_field_placeholder": "请输入内容"})
}

/// HTML 实体反转义后的 UTF-16 长度（常见命名实体与数字实体；未知命名实体按原文计）。
fn entity_utf16_len(raw: &str) -> usize {
    const KNOWN: [&str; 20] = [
        "amp", "lt", "gt", "quot", "apos", "nbsp", "copy", "reg", "hellip", "mdash", "ndash",
        "laquo", "raquo", "middot", "times", "divide", "deg", "plusmn", "trade", "bull",
    ];
    if let Some(number) = raw.strip_prefix("&#").and_then(|r| r.strip_suffix(';')) {
        let code = if let Some(hex) = number.strip_prefix(['x', 'X']) {
            u32::from_str_radix(hex, 16).ok()
        } else {
            number.parse::<u32>().ok()
        };
        return match code.and_then(char::from_u32) {
            Some(c) if u32::from(c) != 0 => c.len_utf16(),
            _ => 1,
        };
    }
    let name = raw.trim_start_matches('&').trim_end_matches(';');
    if KNOWN.contains(&name) {
        1
    } else {
        py::utf16_len(raw)
    }
}

/// `_HtmlMessageSplitter`：按可见内容的 UTF-16 长度切分 HTML，跨块时补齐闭合标签并在下一块重开。
#[derive(Debug, Default)]
pub struct HtmlSplitter {
    chunks: Vec<String>,
    parts: Vec<String>,
    stack: Vec<(String, String)>,
    size: usize,
    limit: usize,
}

impl HtmlSplitter {
    /// 新建（上限至少为 1）。
    #[must_use]
    pub fn new(limit: usize) -> Self {
        Self {
            limit: limit.max(1),
            ..Self::default()
        }
    }

    fn append_content(&mut self, raw: &str, size: usize) {
        if self.size > 0 && self.size + size > self.limit {
            self.flush();
        }
        self.parts.push(raw.to_owned());
        self.size += size;
    }

    fn flush(&mut self) {
        let closing = self
            .stack
            .iter()
            .rev()
            .fold(String::new(), |mut out, (tag, _)| {
                let _ = write!(out, "</{tag}>");
                out
            });
        self.chunks
            .push(format!("{}{closing}", self.parts.concat()));
        self.parts = self.stack.iter().map(|(_, raw)| raw.clone()).collect();
        self.size = 0;
    }

    fn start_tag(&mut self, tag: String, raw: String) {
        self.parts.push(raw.clone());
        self.stack.push((tag, raw));
    }

    fn end_tag(&mut self, tag: &str) {
        self.parts.push(format!("</{tag}>"));
        if self.stack.last().is_some_and(|(t, _)| t == tag) {
            self.stack.pop();
        }
    }

    fn data(&mut self, text: &str) {
        for c in text.chars() {
            let mut buf = [0u8; 4];
            self.append_content(c.encode_utf8(&mut buf), c.len_utf16());
        }
    }

    /// 喂入整段 HTML 并结束，返回分块。
    #[must_use]
    pub fn split(mut self, html: &str) -> Vec<String> {
        let bytes = html.as_bytes();
        let mut i = 0;
        let mut text_start = 0;
        let flush_text = |this: &mut Self, from: usize, to: usize| {
            if from < to {
                this.data(&html[from..to]);
            }
        };
        while i < bytes.len() {
            match bytes[i] {
                b'<' => {
                    if let Some((consumed, token)) = parse_tag(&html[i..]) {
                        flush_text(&mut self, text_start, i);
                        match token {
                            Tag::Start(name, raw, self_closing) => {
                                self.start_tag(name.clone(), raw);
                                if self_closing {
                                    self.end_tag(&name);
                                }
                            }
                            Tag::End(name) => self.end_tag(&name),
                            Tag::Ignored => {}
                        }
                        i += consumed;
                        text_start = i;
                    } else {
                        i += 1;
                    }
                }
                b'&' => {
                    if let Some(len) = entity_len(&html[i..]) {
                        flush_text(&mut self, text_start, i);
                        let raw = &html[i..i + len];
                        let normalized = if raw.ends_with(';') {
                            raw.to_owned()
                        } else {
                            format!("{raw};")
                        };
                        let size = entity_utf16_len(&normalized);
                        self.append_content(&normalized, size);
                        i += len;
                        text_start = i;
                    } else {
                        i += 1;
                    }
                }
                _ => i += 1,
            }
        }
        flush_text(&mut self, text_start, bytes.len());
        if self.size > 0 {
            self.flush();
        }
        self.chunks
    }
}

enum Tag {
    Start(String, String, bool),
    End(String),
    Ignored,
}

/// 解析 `<...>` 标记；不是合法标记时返回 `None`（按文本处理）。
fn parse_tag(s: &str) -> Option<(usize, Tag)> {
    if let Some(rest) = s.strip_prefix("<!--") {
        let end = rest.find("-->")?;
        return Some((4 + end + 3, Tag::Ignored));
    }
    if s.starts_with("<!") || s.starts_with("<?") {
        let end = s.find('>')?;
        return Some((end + 1, Tag::Ignored));
    }
    if let Some(rest) = s.strip_prefix("</") {
        if !rest.starts_with(|c: char| c.is_ascii_alphabetic()) {
            return None;
        }
        let end = rest.find('>')?;
        let name: String = rest[..end]
            .chars()
            .take_while(|c| !c.is_whitespace() && *c != '/')
            .collect::<String>()
            .to_lowercase();
        return Some((2 + end + 1, Tag::End(name)));
    }
    let rest = s.strip_prefix('<')?;
    if !rest.starts_with(|c: char| c.is_ascii_alphabetic()) {
        return None;
    }
    let mut quote: Option<char> = None;
    let mut end = None;
    for (index, c) in rest.char_indices() {
        match quote {
            Some(q) if c == q => quote = None,
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c == '>' => {
                end = Some(index);
                break;
            }
            _ => {}
        }
    }
    let end = end?;
    let inner = &rest[..end];
    let name: String = inner
        .chars()
        .take_while(|c| !c.is_whitespace() && *c != '/')
        .collect::<String>()
        .to_lowercase();
    let self_closing = inner.trim_end().ends_with('/');
    Some((
        1 + end + 1,
        Tag::Start(name, s[..end + 2].to_owned(), self_closing),
    ))
}

/// `&name;`、`&#123;`、`&#x1F;` 的长度（`;` 可省略但其后必须是非字母数字字符）。
fn entity_len(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = 1;
    if bytes.get(1) == Some(&b'#') {
        i = 2;
        let hex = matches!(bytes.get(2), Some(b'x' | b'X'));
        if hex {
            i = 3;
        }
        let start = i;
        while i < bytes.len()
            && (if hex {
                bytes[i].is_ascii_hexdigit()
            } else {
                bytes[i].is_ascii_digit()
            })
        {
            i += 1;
        }
        if i == start {
            return None;
        }
    } else {
        if !bytes.get(1).is_some_and(u8::is_ascii_alphabetic) {
            return None;
        }
        while i < bytes.len()
            && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-' || bytes[i] == b'.')
        {
            i += 1;
        }
    }
    match bytes.get(i) {
        Some(b';') => Some(i + 1),
        Some(_) => Some(i),
        None => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_split_reopens_tags() {
        let chunks = HtmlSplitter::new(5).split("<b>abc &amp; def</b>");
        assert_eq!(chunks, vec!["<b>abc &amp;</b>", "<b> def</b>"]);
    }

    #[test]
    fn plain_split_prefers_newline() {
        assert_eq!(split_plain_text("ab\ncd\nef", 6), vec!["ab\ncd", "ef"]);
        assert_eq!(split_plain_text("abcdef", 4), vec!["abcd", "ef"]);
    }

    #[test]
    fn parse_modes() {
        assert_eq!(normalize_parse_mode(None), "MarkdownV2");
        assert_eq!(normalize_parse_mode(Some(" ")), "");
        assert_eq!(normalize_parse_mode(Some("Html")), "HTML");
        assert_eq!(normalize_parse_mode(Some("mdv2")), "MarkdownV2");
        assert_eq!(normalize_parse_mode(Some("other")), "MarkdownV2");
    }
}
