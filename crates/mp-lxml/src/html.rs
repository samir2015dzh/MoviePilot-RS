//! HTML 解析：移植自 libxml2 2.14 的 `HTMLparser.c`（MIT）。标记按 HTML5 规则切分，树按 libxml2 的
//! 自动闭合表与隐含元素规则构造。只处理已解码的文本，不做编码探测。

use markup5ever::data::NAMED_ENTITIES;

use crate::tree::{DOCUMENT, Data, Document};

/// 新标签隐含结束的元素：`(已打开的元素, 触发闭合的新标签)`。
const START_CLOSE: &[(&str, &[&str])] = &[
    ("a", &["a", "fieldset", "table", "td", "th"]),
    ("address", &["dd", "dl", "dt", "form", "li", "ul"]),
    ("b", &["center", "p", "td", "th"]),
    ("big", &["p"]),
    (
        "caption",
        &["col", "colgroup", "tbody", "tfoot", "thead", "tr"],
    ),
    ("col", &["col", "colgroup", "tbody", "tfoot", "thead", "tr"]),
    ("colgroup", &["colgroup", "tbody", "tfoot", "thead", "tr"]),
    ("dd", &["dt"]),
    ("dir", &["dd", "dl", "dt", "form", "ul"]),
    ("dl", &["form", "li"]),
    ("dt", &["dd", "dl"]),
    ("font", &["center", "td", "th"]),
    ("form", &["form"]),
    ("h1", &["fieldset", "form", "li", "p", "table"]),
    ("h2", &["fieldset", "form", "li", "p", "table"]),
    ("h3", &["fieldset", "form", "li", "p", "table"]),
    ("h4", &["fieldset", "form", "li", "p", "table"]),
    ("h5", &["fieldset", "form", "li", "p", "table"]),
    ("h6", &["fieldset", "form", "li", "p", "table"]),
    (
        "head",
        &[
            "a",
            "abbr",
            "acronym",
            "address",
            "b",
            "bdo",
            "big",
            "blockquote",
            "body",
            "br",
            "center",
            "cite",
            "code",
            "dd",
            "dfn",
            "dir",
            "div",
            "dl",
            "dt",
            "em",
            "fieldset",
            "font",
            "form",
            "frameset",
            "h1",
            "h2",
            "h3",
            "h4",
            "h5",
            "h6",
            "hr",
            "i",
            "iframe",
            "img",
            "kbd",
            "li",
            "listing",
            "map",
            "menu",
            "ol",
            "p",
            "pre",
            "q",
            "s",
            "samp",
            "small",
            "span",
            "strike",
            "strong",
            "sub",
            "sup",
            "table",
            "tt",
            "u",
            "ul",
            "var",
            "xmp",
        ],
    ),
    ("hr", &["form"]),
    ("i", &["center", "p", "td", "th"]),
    ("legend", &["fieldset"]),
    ("li", &["li"]),
    ("link", &["body", "frameset"]),
    (
        "listing",
        &["dd", "dl", "dt", "fieldset", "form", "li", "table", "ul"],
    ),
    ("menu", &["dd", "dl", "dt", "form", "ul"]),
    ("ol", &["form"]),
    ("option", &["optgroup", "option"]),
    (
        "p",
        &[
            "address",
            "blockquote",
            "body",
            "caption",
            "center",
            "col",
            "colgroup",
            "dd",
            "dir",
            "div",
            "dl",
            "dt",
            "fieldset",
            "form",
            "frameset",
            "h1",
            "h2",
            "h3",
            "h4",
            "h5",
            "h6",
            "head",
            "hr",
            "li",
            "listing",
            "menu",
            "ol",
            "p",
            "pre",
            "table",
            "tbody",
            "td",
            "tfoot",
            "th",
            "title",
            "tr",
            "ul",
            "xmp",
        ],
    ),
    (
        "pre",
        &["dd", "dl", "dt", "fieldset", "form", "li", "table", "ul"],
    ),
    ("s", &["p"]),
    ("script", &["noscript"]),
    ("small", &["p"]),
    ("span", &["td", "th"]),
    ("strike", &["p"]),
    ("style", &["body", "frameset"]),
    ("tbody", &["tbody", "tfoot"]),
    ("td", &["tbody", "td", "tfoot", "th", "tr"]),
    ("tfoot", &["tbody"]),
    ("th", &["tbody", "td", "tfoot", "th", "tr"]),
    ("thead", &["tbody", "tfoot"]),
    ("title", &["body", "frameset"]),
    ("tr", &["tbody", "tfoot", "tr"]),
    ("tt", &["p"]),
    ("u", &["p", "td", "th"]),
    ("ul", &["address", "form", "menu", "pre"]),
    (
        "xmp",
        &["dd", "dl", "dt", "fieldset", "form", "li", "table", "ul"],
    ),
];

/// 没有内容的元素。
const EMPTY: &[&str] = &[
    "area", "base", "basefont", "br", "col", "frame", "hr", "img", "input", "isindex", "link",
    "meta", "param",
];

/// 没写值时取属性名为值的布尔属性。
const BOOLEAN_ATTRS: &[&str] = &[
    "checked", "compact", "declare", "defer", "disabled", "ismap", "multiple", "nohref",
    "noresize", "noshade", "nowrap", "readonly", "selected",
];

/// 解析名称时的缓冲上限（字节），超出部分丢弃。
const NAME_LIMIT: usize = 100;
/// 元素嵌套上限；超过后停止解析，保留已有内容。
const MAX_DEPTH: usize = 256;

const C1_REMAP: [u32; 32] = [
    0x20AC, 0x0081, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160, 0x2039,
    0x0152, 0x008D, 0x017D, 0x008F, 0x0090, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014,
    0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0x009D, 0x017E, 0x0178,
];

/// 元素内容的切分方式。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Normal,
    /// 只识别实体与自己的结束标签（`title`、`textarea`）。
    Rcdata,
    /// 只识别自己的结束标签（`style` 等）。
    Rawtext,
    Plaintext,
    Script,
    /// 脚本里的注释。
    ScriptEsc1,
    /// 脚本注释里的 `script` 标签。
    ScriptEsc2,
}

fn mode_of(name: &str) -> Mode {
    match name {
        "title" | "textarea" => Mode::Rcdata,
        "iframe" | "noembed" | "noframes" | "style" | "xmp" => Mode::Rawtext,
        "plaintext" => Mode::Plaintext,
        "script" => Mode::Script,
        _ => Mode::Normal,
    }
}

/// 结束标签的优先级：只能越过优先级不高于自己的元素。
fn end_priority(name: &str) -> u16 {
    match name {
        "div" => 150,
        "td" | "th" => 160,
        "tr" => 170,
        "thead" | "tbody" | "tfoot" => 180,
        "table" => 190,
        "head" | "body" => 200,
        "html" => 220,
        _ => 100,
    }
}

fn closes(new: &str, old: &str) -> bool {
    START_CLOSE
        .binary_search_by(|(name, _)| (*name).cmp(old))
        .is_ok_and(|index| START_CLOSE[index].1.contains(&new))
}

fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | 0x0C)
}

/// 解析进度：是否已经出现过 `head` 或 `body`。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Insert {
    Initial,
    Head,
    Body,
}

struct Parser<'a> {
    text: &'a str,
    bytes: &'a [u8],
    pos: usize,
    document: Document,
    /// 打开的元素：名称与节点。
    open: Vec<(String, u32)>,
    insert: Insert,
    mode: Mode,
    /// 已忽略的多余 `html`、`head`、`body` 开始标签数；对应的结束标签也要忽略。
    ignored: usize,
    stopped: bool,
}

/// 解析整份文档。
pub(crate) fn parse(text: &str) -> Document {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut parser = Parser {
        text,
        bytes: text.as_bytes(),
        pos: 0,
        document: Document::empty(),
        open: Vec::new(),
        insert: Insert::Initial,
        mode: Mode::Normal,
        ignored: 0,
        stopped: false,
    };
    parser.document();
    parser.document
}

/// 已匹配的字符引用：消耗的字节数（含 `&`）与替换文本。
type Reference = (usize, String);

impl Parser<'_> {
    fn byte(&self, offset: usize) -> u8 {
        self.bytes.get(self.pos + offset).copied().unwrap_or(0)
    }

    fn at_end(&self) -> bool {
        self.pos >= self.bytes.len()
    }

    fn skip(&mut self, count: usize) {
        self.pos = (self.pos + count).min(self.bytes.len());
    }

    fn skip_spaces(&mut self) {
        while !self.at_end() && is_space(self.byte(0)) {
            self.pos += 1;
        }
    }

    fn starts_with_ignore_case(&self, needle: &str) -> bool {
        self.bytes[self.pos..]
            .get(..needle.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(needle.as_bytes()))
    }

    fn document(&mut self) {
        self.skip_spaces();
        self.prolog_comments();
        if self.starts_with_ignore_case("<!DOCTYPE") {
            self.doctype();
        }
        self.skip_spaces();
        self.prolog_comments();
        self.content();
    }

    fn prolog_comments(&mut self) {
        loop {
            if self.bytes[self.pos..].starts_with(b"<!--") {
                self.skip(4);
                self.comment(false);
            } else if self.bytes[self.pos..].starts_with(b"<?") {
                self.skip(1);
                self.comment(true);
            } else {
                break;
            }
            self.skip_spaces();
        }
    }

    fn content(&mut self) {
        while !self.stopped && !self.at_end() {
            if self.mode != Mode::Normal || self.byte(0) != b'<' {
                self.char_data();
                continue;
            }
            match self.byte(1) {
                b'/' => self.end_tag(),
                b'!' => {
                    if self.starts_with_ignore_case("<!DOCTYPE") {
                        self.doctype();
                    } else if self.byte(2) == b'-' && self.byte(3) == b'-' {
                        self.skip(4);
                        self.comment(false);
                    } else {
                        self.skip(2);
                        self.comment(true);
                    }
                }
                b'?' => {
                    self.skip(1);
                    self.comment(true);
                }
                next if next.is_ascii_alphabetic() => self.element(),
                _ => {
                    self.start_char_data();
                    self.append_text("<");
                    self.skip(1);
                }
            }
        }
    }

    // ---- 树 ----

    fn current(&self) -> &str {
        self.open.last().map_or("", |(name, _)| name)
    }

    fn parent(&self) -> u32 {
        self.open.last().map_or(DOCUMENT, |(_, id)| *id)
    }

    fn push(&mut self, name: String, attrs: Vec<(Box<str>, String)>) {
        if self.insert < Insert::Head && name == "head" {
            self.insert = Insert::Head;
        }
        if self.insert < Insert::Body && name == "body" {
            self.insert = Insert::Body;
        }
        if self.open.len() >= MAX_DEPTH {
            self.stopped = true;
            return;
        }
        let data = Data::Element {
            name: name.as_str().into(),
            attrs,
        };
        let id = self.document.append(self.parent(), data);
        self.open.push((name, id));
    }

    fn append_text(&mut self, text: &str) {
        if let Some((_, id)) = self.open.last() {
            self.document.append_text(*id, text);
        }
    }

    fn auto_close(&mut self, new: &str) {
        while !self.open.is_empty() && closes(new, self.current()) {
            self.open.pop();
        }
    }

    fn check_implied(&mut self, new: &str) {
        if new == "html" {
            return;
        }
        if self.open.is_empty() {
            self.push("html".to_owned(), Vec::new());
        }
        if matches!(new, "body" | "head") {
            return;
        }
        if self.open.len() <= 1
            && matches!(new, "script" | "style" | "meta" | "link" | "title" | "base")
        {
            if self.insert < Insert::Head {
                self.push("head".to_owned(), Vec::new());
            }
        } else if !matches!(new, "noframes" | "frame" | "frameset")
            && self.insert < Insert::Body
            && !self
                .open
                .iter()
                .any(|(name, _)| name == "body" || name == "head")
        {
            self.push("body".to_owned(), Vec::new());
        }
    }

    fn start_char_data(&mut self) {
        if self.current() == "head" {
            self.auto_close("p");
        }
        self.check_implied("p");
    }

    fn emit(&mut self, text: &str, mode: Mode) {
        let mut rest = text;
        if matches!(mode, Mode::Normal | Mode::Rcdata)
            && matches!(self.current(), "" | "html" | "head")
        {
            let spaces = text.bytes().take_while(|byte| is_space(*byte)).count();
            if spaces > 0 {
                self.append_text(&text[..spaces]);
                rest = &text[spaces..];
            }
            if rest.is_empty() {
                return;
            }
            self.start_char_data();
        }
        self.append_text(rest);
    }

    // ---- 标签 ----

    /// 标签名或属性名：第一个字符总会被消耗，字母转小写。
    fn name(&mut self, attribute: bool) -> String {
        let stop = if attribute { b'=' } else { b' ' };
        let mut out = String::new();
        for ch in self.text[self.pos..].chars() {
            if !out.is_empty()
                && (matches!(ch, '/' | '>')
                    || ch == char::from(stop)
                    || u8::try_from(ch).is_ok_and(is_space))
            {
                break;
            }
            self.pos += ch.len_utf8();
            let ch = if ch == '\0' {
                '\u{fffd}'
            } else {
                ch.to_ascii_lowercase()
            };
            if out.len() + ch.len_utf8() <= NAME_LIMIT {
                out.push(ch);
            }
        }
        out
    }

    fn attribute(&mut self) -> (String, Option<String>) {
        let name = self.name(true);
        self.skip_spaces();
        if self.byte(0) != b'=' {
            return (name, None);
        }
        self.skip(1);
        self.skip_spaces();
        let value = match self.byte(0) {
            quote @ (b'"' | b'\'') => {
                self.skip(1);
                let value = self.data(|byte| byte == quote, false, true);
                if self.byte(0) == quote {
                    self.skip(1);
                }
                value
            }
            _ => self.data(|byte| is_space(byte) || byte == b'>', false, true),
        };
        (name, Some(value))
    }

    /// 读完标签里的全部属性，停在 `>`、`/>` 或文末。
    fn attributes(&mut self) -> Vec<(Box<str>, String)> {
        let mut attrs: Vec<(Box<str>, String)> = Vec::new();
        self.skip_spaces();
        while !self.at_end()
            && self.byte(0) != b'>'
            && !(self.byte(0) == b'/' && self.byte(1) == b'>')
        {
            if self.byte(0) == b'/' {
                self.skip(1);
                self.skip_spaces();
                continue;
            }
            let (name, value) = self.attribute();
            if !attrs.iter().any(|(existing, _)| **existing == name) {
                let value = value.unwrap_or_else(|| {
                    if BOOLEAN_ATTRS.contains(&name.as_str()) {
                        name.clone()
                    } else {
                        String::new()
                    }
                });
                attrs.push((name.into(), value));
            }
            self.skip_spaces();
        }
        attrs
    }

    fn start_tag(&mut self) {
        self.mode = Mode::Normal;
        self.skip(1);
        let name = self.name(false);
        self.auto_close(&name);
        self.check_implied(&name);
        let mut discard = false;
        if name == "html" && !self.open.is_empty() || name == "head" && self.open.len() != 1 {
            discard = true;
            self.ignored += 1;
        }
        if name == "body" {
            let bodies = self.open.iter().filter(|(open, _)| open == "body").count();
            discard |= bodies > 0;
            self.ignored += bodies;
        }
        let attrs = self.attributes();
        if !discard && !self.at_end() {
            self.push(name, attrs);
        }
    }

    fn element(&mut self) {
        self.start_tag();
        if self.open.is_empty() || self.stopped {
            return;
        }
        // 标签被忽略时，下面作用在仍打开的元素上，与 libxml2 一致。
        if self.byte(0) == b'/' && self.byte(1) == b'>' {
            self.skip(2);
            self.open.pop();
            return;
        }
        if self.byte(0) != b'>' {
            return;
        }
        self.skip(1);
        if EMPTY.contains(&self.current()) {
            self.open.pop();
            return;
        }
        self.mode = mode_of(self.current());
    }

    fn end_tag(&mut self) {
        self.mode = Mode::Normal;
        self.skip(2);
        if self.at_end() {
            self.start_char_data();
            self.append_text("</");
            return;
        }
        if self.byte(0) == b'>' {
            self.skip(1);
            return;
        }
        if !self.byte(0).is_ascii_alphabetic() {
            self.comment(true);
            return;
        }
        let name = self.name(false);
        self.attributes();
        if self.byte(0) == b'>' {
            self.skip(1);
        } else if self.byte(0) == b'/' && self.byte(1) == b'>' {
            self.skip(2);
        } else {
            return;
        }
        if self.ignored > 0 && matches!(name.as_str(), "html" | "body" | "head") {
            self.ignored -= 1;
            return;
        }
        let Some(target) = self.open.iter().rposition(|(open, _)| *open == name) else {
            return;
        };
        let priority = end_priority(&name);
        if self.open[target + 1..]
            .iter()
            .any(|(open, _)| end_priority(open) > priority)
        {
            return;
        }
        self.open.truncate(target);
    }

    // ---- 文本 ----

    /// 当前位置（`&`）起的字符引用；不构成引用时返回 `None`。
    fn reference(&self, at: usize, attribute: bool) -> Option<Reference> {
        let rest = &self.bytes[at + 1..];
        if rest.first() == Some(&b'#') {
            let hex = matches!(rest.get(1), Some(b'x' | b'X'));
            let (radix, start) = if hex { (16, 2) } else { (10, 1) };
            let digits = rest[start.min(rest.len())..]
                .iter()
                .take_while(|byte| char::from(**byte).is_digit(radix))
                .count();
            if digits == 0 {
                return None;
            }
            let mut code = 0u32;
            for byte in &rest[start..start + digits] {
                let digit = char::from(*byte).to_digit(radix).unwrap_or(0);
                code = (code * radix + digit).min(0x0011_0000);
            }
            let mut length = 1 + start + digits;
            if rest.get(start + digits) == Some(&b';') {
                length += 1;
            }
            return Some((length, code_point(code).to_string()));
        }
        let letters = rest
            .iter()
            .take_while(|byte| byte.is_ascii_alphanumeric())
            .count();
        let name = std::str::from_utf8(&rest[..letters]).ok()?;
        for end in (1..=letters).rev() {
            let next = rest.get(end).copied().unwrap_or(0);
            let (key, length) = if next == b';' {
                (format!("{};", &name[..end]), end + 1)
            } else if attribute && (next.is_ascii_alphanumeric() || next == b'=') {
                continue;
            } else {
                (name[..end].to_owned(), end)
            };
            if let Some((first, second)) = NAMED_ENTITIES.get(key.as_str())
                && *first != 0
            {
                let text = [*first, *second]
                    .into_iter()
                    .filter(|code| *code != 0)
                    .filter_map(char::from_u32)
                    .collect();
                return Some((length + 1, text));
            }
        }
        None
    }

    /// 读到终止字符为止的数据（属性值、注释），返回替换实体后的文本。
    fn data(&mut self, stop: impl Fn(u8) -> bool, comment: bool, references: bool) -> String {
        let mut out = String::new();
        let mut start = self.pos;
        let mut at = self.pos;
        let mut terminator = 0;
        while at < self.bytes.len() {
            let byte = self.bytes[at];
            if stop(byte) {
                if !comment {
                    break;
                }
                if let Some(length) = comment_end(&self.bytes[at..]) {
                    terminator = length;
                    break;
                }
            }
            let (length, replacement) = match byte {
                b'&' if references => {
                    let Some(reference) = self.reference(at, true) else {
                        at += 1;
                        continue;
                    };
                    reference
                }
                0 => (1, "\u{fffd}".to_owned()),
                b'\r' => (1, carriage_return(self.bytes.get(at + 1))),
                _ => {
                    at += 1;
                    continue;
                }
            };
            out.push_str(&self.text[start..at]);
            out.push_str(&replacement);
            at += length;
            start = at;
        }
        out.push_str(&self.text[start..at]);
        self.pos = at + terminator;
        out
    }

    fn comment(&mut self, bogus: bool) {
        let text = if bogus {
            let text = self.data(|byte| byte == b'>', false, false);
            if self.byte(0) == b'>' {
                self.skip(1);
            }
            text
        } else if self.byte(0) == b'>' {
            self.skip(1);
            String::new()
        } else if self.byte(0) == b'-' && self.byte(1) == b'>' {
            self.skip(2);
            String::new()
        } else {
            self.data(|byte| byte == b'-', true, false)
        };
        self.document.append(self.parent(), Data::Comment(text));
    }

    /// DOCTYPE 不进树，只需跳到结尾；带引号的标识里可以没有 `>`。
    fn doctype(&mut self) {
        self.skip(9);
        self.skip_spaces();
        if !self.at_end() && self.byte(0) != b'>' {
            self.data(|byte| is_space(byte) || byte == b'>', false, false);
            self.skip_spaces();
        }
        if self.starts_with_ignore_case("PUBLIC") {
            self.skip(6);
            self.skip_spaces();
            if self.doctype_literal() {
                self.skip_spaces();
                self.doctype_literal();
            }
        } else if self.starts_with_ignore_case("SYSTEM") {
            self.skip(6);
            self.skip_spaces();
            self.doctype_literal();
        }
        while !self.at_end() && self.byte(0) != b'>' {
            self.pos += 1;
        }
        self.skip(1);
    }

    fn doctype_literal(&mut self) -> bool {
        let quote = self.byte(0);
        if !matches!(quote, b'"' | b'\'') {
            return false;
        }
        self.skip(1);
        self.data(|byte| byte == quote || byte == b'>', false, false);
        if self.byte(0) == quote {
            self.skip(1);
        }
        true
    }

    fn char_data(&mut self) {
        let mut mode = self.mode;
        let mut start = self.pos;
        let mut at = self.pos;
        let mut complete = false;
        while at < self.bytes.len() && !self.stopped {
            let (length, replacement) = match self.bytes[at] {
                b'<' if mode == Mode::Normal => {
                    complete = true;
                    break;
                }
                b'<' if mode != Mode::Plaintext => {
                    if self.raw_tag(at, &mut mode) {
                        complete = true;
                        break;
                    }
                    at += 1;
                    continue;
                }
                b'-' if matches!(mode, Mode::ScriptEsc1 | Mode::ScriptEsc2)
                    && self.bytes[at..].starts_with(b"-->") =>
                {
                    mode = Mode::Script;
                    at += 1;
                    continue;
                }
                b'&' if matches!(mode, Mode::Normal | Mode::Rcdata) => {
                    let Some(reference) = self.reference(at, false) else {
                        at += 1;
                        continue;
                    };
                    reference
                }
                0 => (1, "\u{fffd}".to_owned()),
                b'\r' => (1, carriage_return(self.bytes.get(at + 1))),
                _ => {
                    at += 1;
                    continue;
                }
            };
            self.emit_range(start, at, mode);
            if !replacement.is_empty() {
                self.emit(&replacement, mode);
            }
            at += length;
            start = at;
        }
        self.emit_range(start, at, mode);
        self.pos = at;
        self.mode = if complete { Mode::Normal } else { mode };
    }

    fn emit_range(&mut self, start: usize, end: usize, mode: Mode) {
        if end > start {
            let text = self.text;
            self.emit(&text[start..end], mode);
        }
    }

    /// 原始文本里遇到 `<`：更新脚本注释状态，返回是否是当前元素的结束标签。
    fn raw_tag(&self, at: usize, mode: &mut Mode) -> bool {
        let rest = &self.bytes[at + 1..];
        if *mode == Mode::Script && rest.first() == Some(&b'!') {
            if rest.starts_with(b"!--") {
                *mode = Mode::ScriptEsc1;
            }
            return false;
        }
        let closing = rest.first() == Some(&b'/');
        if !closing && *mode != Mode::ScriptEsc1 {
            return false;
        }
        let rest = &rest[usize::from(closing)..];
        let name = self.current().as_bytes();
        let matched = rest.len() > name.len()
            && rest[..name.len()]
                .iter()
                .zip(name)
                .all(|(a, b)| a | 0x20 == *b)
            && (matches!(rest[name.len()], b'>' | b'/') || is_space(rest[name.len()]));
        if !matched {
            return false;
        }
        match (*mode, closing) {
            (Mode::ScriptEsc1, false) => *mode = Mode::ScriptEsc2,
            (Mode::ScriptEsc2, _) => *mode = Mode::ScriptEsc1,
            _ => return true,
        }
        false
    }
}

/// 注释结尾的长度；`rest` 以 `-` 开头。文末的不完整结尾也算。
fn comment_end(rest: &[u8]) -> Option<usize> {
    match rest {
        [_] => Some(1),
        [_, b'-'] => Some(2),
        [_, b'-', b'>', ..] | [_, b'-', b'!'] => Some(3),
        [_, b'-', b'!', b'>', ..] => Some(4),
        _ => None,
    }
}

/// `\r\n` 合并为 `\n`，单独的 `\r` 也换成 `\n`。
fn carriage_return(next: Option<&u8>) -> String {
    if next == Some(&b'\n') {
        String::new()
    } else {
        "\n".to_owned()
    }
}

fn code_point(code: u32) -> char {
    let code = match code {
        0x80..=0x9F => C1_REMAP[code as usize - 0x80],
        0 => 0xFFFD,
        _ => code,
    };
    char::from_u32(code).unwrap_or('\u{fffd}')
}
