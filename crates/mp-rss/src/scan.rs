//! 上游扩展使用的拉取式 XML 分词（quick-xml 0.42 的默认配置）：只检查标签成对与标记是否闭合，不检查文档结构。
//!
//! 任何语法错误都会让扩展放弃整份报文，由 [`crate::xml`] 的容错解析接手，所以这里遇到错误即停止。

/// 分词错误的说明。
pub(crate) type ScanError = String;

/// XML 空白。
const fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\r' | b'\n' | b'\t')
}

/// 一个标签的内容（不含尖括号）。
#[derive(Debug, Clone, Copy)]
pub(crate) struct Tag<'a> {
    content: &'a str,
    name_len: usize,
}

impl<'a> Tag<'a> {
    fn new(content: &'a str) -> Self {
        let name_len = content.bytes().take_while(|b| !is_space(*b)).count();
        Self { content, name_len }
    }

    /// 完整标签名。
    pub(crate) fn name(self) -> &'a str {
        &self.content[..self.name_len]
    }

    /// 去掉前缀的小写标签名。
    pub(crate) fn local_name(self) -> String {
        let name = self.name();
        name.rsplit_once(':')
            .map_or(name, |(_, local)| local)
            .to_ascii_lowercase()
    }

    /// 按完整名称（忽略大小写）查找属性，返回规范化后的值；目标属性之前的语法错误会中止查找。
    pub(crate) fn attribute(self, name: &str) -> Result<Option<String>, ScanError> {
        let bytes = self.content.as_bytes();
        let mut at = self.name_len;
        loop {
            while bytes.get(at).copied().is_some_and(is_space) {
                at += 1;
            }
            if at >= bytes.len() {
                return Ok(None);
            }
            let start = at;
            at += 1;
            while bytes.get(at).is_some_and(|b| *b != b'=' && !is_space(*b)) {
                at += 1;
            }
            let end = at;
            while bytes.get(at).copied().is_some_and(is_space) {
                at += 1;
            }
            if bytes.get(at) != Some(&b'=') {
                return Err(format!(
                    "position {at}: attribute key must be directly followed by `=` or space"
                ));
            }
            at += 1;
            while bytes.get(at).copied().is_some_and(is_space) {
                at += 1;
            }
            let quote = match bytes.get(at) {
                Some(quote @ (b'"' | b'\'')) => *quote,
                Some(_) => {
                    return Err(format!(
                        "position {at}: attribute value must be enclosed in `\"` or `'`"
                    ));
                }
                None => {
                    return Err(format!(
                        "position {at}: `=` must be followed by an attribute value"
                    ));
                }
            };
            at += 1;
            let value = at;
            let len = bytes[at..]
                .iter()
                .position(|b| *b == quote)
                .ok_or_else(|| {
                    format!("position {at}: missing closing quote in attribute value")
                })?;
            at += len + 1;
            if self.content[start..end].eq_ignore_ascii_case(name) {
                return normalize_attribute(&self.content[value..value + len]).map(Some);
            }
        }
    }
}

/// 字符引用；号码无效时出错。
fn char_reference(number: &str) -> Result<char, ScanError> {
    let invalid = |reason: &str| format!("invalid character reference: {reason}");
    let (digits, radix) = number.strip_prefix('x').map_or((number, 10), |h| (h, 16));
    if digits.starts_with(['+', '-']) {
        return Err(invalid("unexpected number sign"));
    }
    let code = u32::from_str_radix(digits, radix).map_err(|e| invalid(&e.to_string()))?;
    if code == 0 {
        return Err(invalid("0x0 character is not permitted in XML"));
    }
    char::from_u32(code).ok_or_else(|| invalid(&format!("`{code}` is not a valid codepoint")))
}

/// 预定义实体。
fn predefined(name: &str) -> Option<char> {
    Some(match name {
        "lt" => '<',
        "gt" => '>',
        "amp" => '&',
        "apos" => '\'',
        "quot" => '"',
        _ => return None,
    })
}

/// 属性值规范化：换行与制表符变空格，展开字符引用与预定义实体；未知实体出错。
fn normalize_attribute(raw: &str) -> Result<String, ScanError> {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(at) = rest.find(['\t', '\r', '\n', '&']) {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        if let Some(after) = rest.strip_prefix('&') {
            let end = after
                .find(';')
                .ok_or_else(|| "cannot find ';' after '&'".to_owned())?;
            let name = &after[..end];
            out.push(match name.strip_prefix('#') {
                Some(number) => char_reference(number)?,
                None => predefined(name).ok_or_else(|| format!("unrecognized entity `{name}`"))?,
            });
            rest = &after[end + 1..];
        } else {
            out.push(' ');
            rest = rest.strip_prefix("\r\n").unwrap_or(&rest[1..]);
        }
    }
    out.push_str(rest);
    Ok(out)
}

/// 文本中的引用：字符引用无效时出错，未知实体保留原文。
pub(crate) fn push_reference(out: &mut String, name: &str) -> Result<(), ScanError> {
    if let Some(number) = name.strip_prefix('#') {
        out.push(char_reference(number)?);
    } else if let Some(c) = predefined(name) {
        out.push(c);
    } else {
        out.push('&');
        out.push_str(name);
        out.push(';');
    }
    Ok(())
}

/// 分词事件；注释、处理指令、声明与 DOCTYPE 在内部跳过。
#[derive(Debug, Clone, Copy)]
pub(crate) enum Event<'a> {
    /// 开始标签
    Start(Tag<'a>),
    /// 自闭合标签
    Empty(Tag<'a>),
    /// 结束标签
    End,
    /// 普通文本或 CDATA
    Text(&'a str),
    /// 实体或字符引用的名称
    Reference(&'a str),
}

/// 分词器。
#[derive(Debug)]
pub(crate) struct Scanner<'a> {
    rest: &'a str,
    opened: Vec<&'a str>,
}

const UNCLOSED: &str = "syntax error: markup not closed before end of input";

impl<'a> Scanner<'a> {
    pub(crate) fn new(text: &'a str) -> Self {
        Self {
            rest: text.strip_prefix('\u{feff}').unwrap_or(text),
            opened: Vec::new(),
        }
    }

    /// 取出前 `len` 字节。
    fn take(&mut self, len: usize) -> &'a str {
        let (head, rest) = self.rest.split_at(len);
        self.rest = rest;
        head
    }

    /// 下一个事件；文档结束（不要求标签全部闭合）时为 `None`。
    pub(crate) fn next(&mut self) -> Result<Option<Event<'a>>, ScanError> {
        loop {
            let bytes = self.rest.as_bytes();
            match bytes {
                [] => return Ok(None),
                [b'&', ..] => {
                    let end = bytes[1..]
                        .iter()
                        .position(|b| matches!(b, b';' | b'&' | b'<'))
                        .map(|i| i + 1)
                        .filter(|i| bytes[*i] == b';')
                        .ok_or("entity or character reference not closed: `;` not found")?;
                    let reference = self.take(end + 1);
                    return Ok(Some(Event::Reference(&reference[1..end])));
                }
                [b'<', b'!', ..] => {
                    if let Some(event) = self.bang()? {
                        return Ok(Some(event));
                    }
                }
                [b'<', b'?', ..] => {
                    // `<?>` 不是完整的处理指令，算语法错误。
                    let end = self
                        .rest
                        .find("?>")
                        .filter(|end| *end > 1)
                        .ok_or(UNCLOSED)?;
                    self.take(end + 2);
                }
                [b'<', slash, ..] => {
                    let end = element_end(&bytes[1..]).ok_or(UNCLOSED)? + 1;
                    let tag = self.take(end + 1);
                    if *slash == b'/' {
                        return self.close(&tag[2..end]).map(Some);
                    }
                    let content = &tag[1..end];
                    if let Some(content) = content.strip_suffix('/') {
                        return Ok(Some(Event::Empty(Tag::new(content))));
                    }
                    let tag = Tag::new(content);
                    self.opened.push(tag.name());
                    return Ok(Some(Event::Start(tag)));
                }
                [b'<'] => return Err(UNCLOSED.to_owned()),
                _ => {
                    let end = self.rest.find(['<', '&']).unwrap_or(self.rest.len());
                    return Ok(Some(Event::Text(self.take(end))));
                }
            }
        }
    }

    fn close(&mut self, content: &str) -> Result<Event<'a>, ScanError> {
        let trimmed = content.trim_end_matches([' ', '\r', '\n', '\t']);
        // 全是空白时保留原文，与任何名称都不相等。
        let name = if trimmed.is_empty() { content } else { trimmed };
        match self.opened.pop() {
            Some(expected) if expected == name => Ok(Event::End),
            Some(expected) => Err(format!(
                "ill-formed document: expected `</{expected}>`, but `</{name}>` was found"
            )),
            None => Err(format!(
                "ill-formed document: close tag `</{name}>` does not match any open tag"
            )),
        }
    }

    /// `<!` 开头的标记：CDATA 返回文本，注释与 DOCTYPE 跳过。
    fn bang(&mut self) -> Result<Option<Event<'a>>, ScanError> {
        let rest = self.rest;
        match rest.as_bytes().get(2) {
            Some(b'[') => {
                let body = rest.strip_prefix("<![CDATA[").ok_or(UNCLOSED)?;
                let end = body.find("]]>").ok_or(UNCLOSED)?;
                self.take(9 + end + 3);
                Ok(Some(Event::Text(&body[..end])))
            }
            Some(b'-') => {
                let body = rest.strip_prefix("<!--").ok_or(UNCLOSED)?;
                let end = body.find("-->").ok_or(UNCLOSED)?;
                self.take(4 + end + 3);
                Ok(None)
            }
            Some(b'D' | b'd') => {
                let len = doctype_end(rest.as_bytes()).ok_or(UNCLOSED)?;
                let doctype = self.take(len + 1);
                let named = doctype
                    .get(2..9)
                    .is_some_and(|head| head.eq_ignore_ascii_case("DOCTYPE"))
                    && doctype[9..len].bytes().any(|b| !is_space(b));
                if named {
                    Ok(None)
                } else {
                    Err("DOCTYPE declaration is not valid".to_owned())
                }
            }
            _ => Err("syntax error: unknown or missed symbol in markup".to_owned()),
        }
    }
}

/// 标签结尾 `>` 的位置，跳过引号中的 `>`。
fn element_end(bytes: &[u8]) -> Option<usize> {
    let mut quote = None;
    bytes.iter().position(|byte| match (quote, byte) {
        (None, b'>') => true,
        (None, b'\'' | b'"') => {
            quote = Some(*byte);
            false
        }
        (Some(open), _) if open == *byte => {
            quote = None;
            false
        }
        _ => false,
    })
}

fn find(bytes: &[u8], from: usize, target: &[u8]) -> Option<usize> {
    bytes
        .get(from..)?
        .windows(target.len())
        .position(|w| w == target)
        .map(|i| i + from)
}

/// DOCTYPE 结尾 `>` 的位置，跳过引号与内部子集。
fn doctype_end(bytes: &[u8]) -> Option<usize> {
    let mut at = 0;
    loop {
        match *bytes.get(at)? {
            quote @ (b'\'' | b'"') => at = find(bytes, at + 1, &[quote])? + 1,
            b'>' => return Some(at),
            b'[' => break,
            _ => at += 1,
        }
    }
    at += 1;
    loop {
        match *bytes.get(at)? {
            b']' => return find(bytes, at, b">"),
            b'<' => {
                let markup = &bytes[at + 1..];
                let quoted = ["!ENTITY", "!ATTLIST", "!NOTATION"]
                    .into_iter()
                    .find(|name| markup.starts_with(name.as_bytes()));
                at = if markup.starts_with(b"?") {
                    find(bytes, at + 2, b"?>")? + 2
                } else if markup.starts_with(b"!--") {
                    find(bytes, at + 4, b"-->")? + 3
                } else if let Some(name) = quoted {
                    let from = at + 1 + name.len();
                    from + element_end(&bytes[from..])? + 1
                } else {
                    find(bytes, at + 1, b">")? + 1
                };
            }
            _ => at += 1,
        }
    }
}
