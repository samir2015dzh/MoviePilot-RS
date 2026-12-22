//! `lxml.etree.XMLParser(recover=True, strip_cdata=False, resolve_entities=False)` 的最小替代：按 libxml2 2.14 的
//! 容错规则建树，只保留 RSS 取值需要的内容（元素、属性、文本）。
//!
//! 容错规则里几处影响取值的行为：裸 `&` 后的名称一并丢弃；报文出现首个语法错误后，文本里的 `&amp;` 等预定义
//! 实体不再展开而是丢弃；未知实体在树中占一个节点，会截断前面的文本。
//!
//! 与 `lxml` 的差异：忽略 XML 声明中的编码（传入的已是解码后的文本，Python 会按声明再解码一次而得到乱码）；
//! 不支持在内部子集里声明的实体与默认属性。

/// 元素嵌套上限（`huge_tree=False`）。
const MAX_DEPTH: usize = 256;

/// 代理项字符引用在 libxml2 中会写成无效的 UTF-8；用非字符标记，取值方据此判断文本已损坏。
pub(crate) const BROKEN: char = '\u{FFFF}';

#[derive(Debug)]
enum Node {
    Element {
        name: String,
        namespaced: bool,
        attributes: Vec<(String, String)>,
        children: Vec<usize>,
    },
    Text(String),
    /// 注释、处理指令与未展开的实体
    Other,
}

/// 容错解析得到的树。
#[derive(Debug, Default)]
pub(crate) struct Tree {
    nodes: Vec<Node>,
    root: Option<usize>,
}

impl Tree {
    /// 解析整份报文。
    pub(crate) fn parse(text: &str) -> Self {
        let mut parser = Parser::new(text);
        parser.document();
        parser.tree
    }

    /// 根元素。
    pub(crate) fn root(&self) -> Option<TreeNode<'_>> {
        self.root.map(|at| TreeNode { tree: self, at })
    }
}

/// 树中的一个元素。
#[derive(Debug, Clone, Copy)]
pub(crate) struct TreeNode<'a> {
    tree: &'a Tree,
    at: usize,
}

impl<'a> TreeNode<'a> {
    fn child_ids(self) -> &'a [usize] {
        match &self.tree.nodes[self.at] {
            Node::Element { children, .. } => children,
            Node::Text(_) | Node::Other => &[],
        }
    }

    fn is_element(self) -> bool {
        matches!(self.tree.nodes[self.at], Node::Element { .. })
    }

    /// 没有命名空间且名称相同（`XPath` 的无前缀名称测试）。
    pub(crate) fn is(self, expected: &str) -> bool {
        matches!(&self.tree.nodes[self.at], Node::Element { name, namespaced: false, .. } if name == expected)
    }

    /// 本地名。
    pub(crate) fn local_name(self) -> &'a str {
        match &self.tree.nodes[self.at] {
            Node::Element { name, .. } => name,
            Node::Text(_) | Node::Other => "",
        }
    }

    /// 属性值。
    pub(crate) fn get(self, name: &str) -> Option<&'a str> {
        match &self.tree.nodes[self.at] {
            Node::Element { attributes, .. } => attributes
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.as_str()),
            Node::Text(_) | Node::Other => None,
        }
    }

    /// 首个非文本子节点之前的文本（`Element.text`）。
    pub(crate) fn text(self) -> Option<String> {
        let mut out: Option<String> = None;
        for child in self.child_ids() {
            let Node::Text(text) = &self.tree.nodes[*child] else {
                break;
            };
            out.get_or_insert_default().push_str(text);
        }
        out
    }

    /// 子元素。
    pub(crate) fn children(self) -> impl Iterator<Item = Self> {
        self.child_ids()
            .iter()
            .map(move |at| Self {
                tree: self.tree,
                at: *at,
            })
            .filter(|node| node.is_element())
    }

    /// 全部后代元素，按文档顺序。
    pub(crate) fn descendants(self) -> impl Iterator<Item = Self> {
        let mut stack: Vec<usize> = self.child_ids().iter().rev().copied().collect();
        std::iter::from_fn(move || {
            while let Some(at) = stack.pop() {
                let node = Self {
                    tree: self.tree,
                    at,
                };
                if node.is_element() {
                    stack.extend(node.child_ids().iter().rev());
                    return Some(node);
                }
            }
            None
        })
    }
}

/// 第一个元素的本地名（`iterparse(recover=True)` 的首个 `start` 事件）。
pub(crate) fn first_element(text: &str) -> Option<String> {
    let mut parser = Parser::new(text);
    parser.first_only = true;
    parser.document();
    parser.tree.root().map(|root| root.local_name().to_owned())
}

/// 尚未闭合的元素。
#[derive(Debug)]
struct Open {
    node: usize,
    prefix: Option<String>,
    name: String,
    namespaces: usize,
}

#[derive(Debug)]
#[allow(clippy::struct_excessive_bools)]
struct Parser<'a> {
    text: &'a str,
    bytes: &'a [u8],
    at: usize,
    well_formed: bool,
    /// 有外部子集时，未声明的实体不算语法错误
    external_subset: bool,
    /// 只读第一个元素
    first_only: bool,
    stopped: bool,
    tree: Tree,
    open: Vec<Open>,
    /// 命名空间声明：前缀（默认命名空间为 `None`）与是否绑定到非空地址
    namespaces: Vec<(Option<String>, bool)>,
}

const fn is_blank(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r')
}

const fn is_xml_char(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\r' | '\u{20}'..='\u{D7FF}' | '\u{E000}'..='\u{FFFD}' | '\u{10000}'..='\u{10FFFF}')
}

const fn is_name_start(c: char) -> bool {
    matches!(c,
        'a'..='z' | 'A'..='Z' | '_' | ':'
        | '\u{C0}'..='\u{D6}' | '\u{D8}'..='\u{F6}' | '\u{F8}'..='\u{2FF}'
        | '\u{370}'..='\u{37D}' | '\u{37F}'..='\u{1FFF}' | '\u{200C}'..='\u{200D}'
        | '\u{2070}'..='\u{218F}' | '\u{2C00}'..='\u{2FEF}' | '\u{3001}'..='\u{D7FF}'
        | '\u{F900}'..='\u{FDCF}' | '\u{FDF0}'..='\u{FFFD}' | '\u{10000}'..='\u{EFFFF}')
}

const fn is_name_char(c: char) -> bool {
    is_name_start(c)
        || matches!(c, '0'..='9' | '-' | '.' | '\u{B7}' | '\u{300}'..='\u{36F}' | '\u{203F}'..='\u{2040}')
}

/// 普通文本的快速通道字符：除换行、`&`、`<`、`]` 外的 ASCII 可见字符与制表符。
const fn is_plain(byte: u8) -> bool {
    matches!(byte, b'\t' | 0x20..=0x7F) && !matches!(byte, b'&' | b'<' | b']')
}

fn predefined(name: &str) -> Option<&'static str> {
    Some(match name {
        "lt" => "<",
        "gt" => ">",
        "amp" => "&",
        "apos" => "'",
        "quot" => "\"",
        _ => return None,
    })
}

impl<'a> Parser<'a> {
    fn new(text: &'a str) -> Self {
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        Self {
            text,
            bytes: text.as_bytes(),
            at: 0,
            well_formed: true,
            external_subset: false,
            first_only: false,
            stopped: false,
            tree: Tree::default(),
            open: Vec::new(),
            namespaces: Vec::new(),
        }
    }

    /// 当前位置之后第 `offset` 个字节，越界为 0。
    fn peek(&self, offset: usize) -> u8 {
        self.byte(self.at + offset)
    }

    fn byte(&self, at: usize) -> u8 {
        self.bytes.get(at).copied().unwrap_or(0)
    }

    fn rest(&self) -> &'a str {
        &self.text[self.at..]
    }

    fn at_end(&self) -> bool {
        self.at >= self.bytes.len()
    }

    /// 当前字符；换行归一后返回字符与应跳过的字节数。
    fn current(&self) -> Option<(char, usize)> {
        let c = self.rest().chars().next()?;
        Some(match c {
            '\r' if self.peek(1) == b'\n' => ('\n', 2),
            '\r' => ('\n', 1),
            _ => (c, c.len_utf8()),
        })
    }

    fn fail(&mut self) {
        self.well_formed = false;
    }

    /// 跳过空白，返回是否跳过了内容。
    fn skip_blanks(&mut self) -> bool {
        let start = self.at;
        while is_blank(self.peek(0)) {
            self.at += 1;
        }
        self.at > start
    }

    fn take_while(&mut self, accept: impl Fn(char) -> bool) -> &'a str {
        let rest = self.rest();
        let len = rest.find(|c: char| !accept(c)).unwrap_or(rest.len());
        self.at += len;
        &rest[..len]
    }

    fn name(&mut self) -> Option<&'a str> {
        if !self.rest().starts_with(is_name_start) {
            return None;
        }
        Some(self.take_while(is_name_char))
    }

    fn nc_name(&mut self) -> Option<&'a str> {
        if !self.rest().starts_with(|c| c != ':' && is_name_start(c)) {
            return None;
        }
        Some(self.take_while(|c| c != ':' && is_name_char(c)))
    }

    /// 带前缀的名称；写法不合规的整体作为本地名。
    fn qualified_name(&mut self) -> Option<(Option<&'a str>, &'a str)> {
        let start = self.at;
        let first = self.nc_name();
        let mut prefix = None;
        let mut local = first;
        if first.is_some() && self.peek(0) == b':' {
            self.at += 1;
            prefix = first;
            local = self.nc_name();
        }
        match local {
            Some(local) if self.peek(0) != b':' => Some((prefix, local)),
            _ if first.is_none() && self.peek(0) != b':' => None,
            _ => {
                self.take_while(is_name_char);
                Some((None, &self.text[start..self.at]))
            }
        }
    }

    fn document(&mut self) {
        if self.at_end() {
            return;
        }
        if self.rest().starts_with("<?xml") && is_blank(self.peek(5)) {
            self.declaration();
            self.skip_blanks();
        }
        self.misc();
        if self.rest().starts_with("<!DOCTYPE") {
            self.doctype();
            self.misc();
        }
        if self.peek(0) != b'<' {
            return;
        }
        if self.start_element() && !self.stopped {
            self.content();
        }
    }

    /// XML 声明只检查大致写法；写错时跳到第一个 `>` 之后。
    fn declaration(&mut self) {
        let rest = self.rest();
        let end = rest.find('>').map_or(rest.len(), |i| i + 1);
        let body = rest[5..end].strip_suffix("?>");
        if !body.is_some_and(valid_declaration) {
            self.fail();
        }
        self.at += end;
    }

    /// 注释、处理指令与空白。
    fn misc(&mut self) {
        loop {
            self.skip_blanks();
            let rest = self.rest();
            if rest.starts_with("<?") {
                self.instruction();
            } else if rest.starts_with("<!--") {
                self.comment();
            } else {
                break;
            }
        }
    }

    fn literal(&mut self) -> bool {
        let quote = self.peek(0);
        if !matches!(quote, b'"' | b'\'') {
            return false;
        }
        match self.rest()[1..].find(char::from(quote)) {
            Some(len) => {
                self.at += len + 2;
                true
            }
            None => false,
        }
    }

    fn doctype(&mut self) {
        self.at += 9;
        if !self.skip_blanks() {
            self.fail();
        }
        if self.name().is_none() {
            self.fail();
        }
        self.skip_blanks();
        let public = self.rest().starts_with("PUBLIC");
        if public || self.rest().starts_with("SYSTEM") {
            self.at += 6;
            for _ in 0..=u8::from(public) {
                let spaced = self.skip_blanks();
                if self.literal() {
                    self.external_subset = true;
                } else {
                    self.fail();
                }
                if !spaced {
                    self.fail();
                }
            }
            self.skip_blanks();
        }
        match self.peek(0) {
            b'[' => self.internal_subset(),
            b'>' => self.at += 1,
            _ => self.fail(),
        }
    }

    /// 内部子集只跳过，不记录声明。
    fn internal_subset(&mut self) {
        self.at += 1;
        self.skip_blanks();
        while !self.at_end() && self.peek(0) != b']' {
            let rest = self.rest();
            if rest.starts_with("<?") {
                self.instruction();
            } else if rest.starts_with("<!--") {
                self.comment();
            } else if rest.starts_with("<!") {
                self.at += 2;
                while !self.at_end() && self.peek(0) != b'>' {
                    if !self.literal() {
                        self.at += self.rest().chars().next().map_or(1, char::len_utf8);
                    }
                }
                self.at = (self.at + 1).min(self.bytes.len());
            } else if rest.starts_with('%') {
                self.take_while(|c| c != ';');
                self.at = (self.at + 1).min(self.bytes.len());
                self.external_subset = true;
            } else {
                self.fail();
                break;
            }
            self.skip_blanks();
        }
        if self.peek(0) == b']' {
            self.at += 1;
            self.skip_blanks();
        }
        if self.well_formed && self.peek(0) != b'>' {
            self.fail();
            return;
        }
        self.at += self.rest().chars().next().map_or(0, char::len_utf8);
    }

    fn append(&mut self, node: Node) -> usize {
        let id = self.tree.nodes.len();
        self.tree.nodes.push(node);
        if let Some(open) = self.open.last()
            && let Node::Element { children, .. } = &mut self.tree.nodes[open.node]
        {
            children.push(id);
        }
        id
    }

    fn append_other(&mut self) {
        if !self.open.is_empty() {
            self.append(Node::Other);
        }
    }

    /// 追加文本；相邻文本合并成一个节点。
    fn append_text(&mut self, text: &str) {
        let Some(open) = self.open.last() else { return };
        if text.is_empty() {
            return;
        }
        let last = match &self.tree.nodes[open.node] {
            Node::Element { children, .. } => children.last().copied(),
            Node::Text(_) | Node::Other => None,
        };
        if let Some(Node::Text(existing)) = last.map(|id| &mut self.tree.nodes[id]) {
            existing.push_str(text);
        } else {
            self.append(Node::Text(text.to_owned()));
        }
    }

    /// 读到 `end` 为止；遇到非法字符或结尾时返回 `None`，停在该处。
    fn until(&mut self, end: &str) -> Option<String> {
        let mut out = String::new();
        while let Some((c, len)) = self.current() {
            if self.rest().starts_with(end) {
                self.at += end.len();
                return Some(out);
            }
            if !is_xml_char(c) {
                break;
            }
            out.push(c);
            self.at += len;
        }
        None
    }

    /// 注释。ASCII 快速通道把 `--` 成对跳过，因此 `--->` 不算结尾；转入逐字符处理后则算。
    fn comment(&mut self) {
        self.at += 4;
        let mut scan = self.at;
        loop {
            while self.byte(scan) != b'-' && matches!(self.byte(scan), b'\t' | b'\n' | 0x20..=0x7F)
            {
                scan += 1;
            }
            self.at = scan;
            let rest = &self.bytes[scan..];
            if rest.starts_with(b"\r\n") {
                self.at += 1;
                scan += 2;
            } else if rest.starts_with(b"-->") {
                self.at += 3;
                self.append_other();
                return;
            } else if rest.starts_with(b"--") {
                self.fail();
                scan += 2;
            } else if rest.starts_with(b"-") {
                scan += 1;
            } else {
                break;
            }
        }
        self.comment_slow();
    }

    fn comment_slow(&mut self) {
        let mut previous = [None; 2];
        while let Some((c, len)) = self.current() {
            if !is_xml_char(c) {
                break;
            }
            let dashes = previous == [Some('-'); 2];
            if dashes && c == '>' {
                self.at += 1;
                self.append_other();
                return;
            }
            if dashes {
                self.fail();
            }
            previous = [previous[1], Some(c)];
            self.at += len;
        }
        self.fail();
    }

    fn instruction(&mut self) {
        self.at += 2;
        let Some(target) = self.name() else {
            self.fail();
            return;
        };
        if target.eq_ignore_ascii_case("xml") {
            self.fail();
        }
        if !self.rest().starts_with("?>") && !self.skip_blanks() {
            self.fail();
        }
        if self.until("?>").is_none() {
            self.fail();
            return;
        }
        self.append_other();
    }

    /// 元素内容，直到根元素闭合或报文结束。
    fn content(&mut self) {
        while !self.at_end() && !self.stopped && !self.open.is_empty() {
            let rest = self.rest();
            if rest.starts_with("<?") {
                self.instruction();
            } else if rest.starts_with("<![CDATA[") {
                self.at += 9;
                match self.until("]]>") {
                    Some(text) => self.append_text(&text),
                    None => self.fail(),
                }
            } else if rest.starts_with("<!--") {
                self.comment();
            } else if rest.starts_with("</") {
                self.end_element();
            } else if rest.starts_with('<') {
                self.start_element();
            } else if rest.starts_with('&') {
                self.reference();
            } else {
                self.characters();
            }
        }
    }

    fn pop(&mut self) {
        if let Some(open) = self.open.pop() {
            self.namespaces
                .truncate(self.namespaces.len() - open.namespaces);
        }
    }

    /// 结束标签总是闭合当前元素，即使名称不符。
    fn end_element(&mut self) {
        self.at += 2;
        let Some(open) = self.open.last() else { return };
        let full = match &open.prefix {
            Some(prefix) => format!("{prefix}:{}", open.name),
            None => open.name.clone(),
        };
        let prefixed = open.prefix.is_some();
        let found = if prefixed {
            self.qualified_name().map(|(prefix, local)| {
                prefix.map_or_else(|| local.to_owned(), |p| format!("{p}:{local}"))
            })
        } else {
            self.name().map(str::to_owned)
        };
        self.skip_blanks();
        if self.peek(0) == b'>' {
            self.at += 1;
        } else {
            self.fail();
        }
        if found.as_deref() != Some(&full) {
            self.fail();
        }
        self.pop();
    }

    /// 解析开始标签；元素打开（等待内容）时返回真。
    fn start_element(&mut self) -> bool {
        if self.open.len() > MAX_DEPTH {
            self.fail();
            self.stopped = true;
            return false;
        }
        self.at += 1;
        let Some((prefix, local)) = self.qualified_name() else {
            self.fail();
            return false;
        };
        self.skip_blanks();
        let declared = self.namespaces.len();
        let mut attributes: Vec<(String, String)> = Vec::new();
        while !matches!(self.peek(0), b'>' | 0)
            && !self.rest().starts_with("/>")
            && self.rest().starts_with(is_xml_char)
        {
            let Some((attr_prefix, attr_name)) = self.qualified_name() else {
                self.fail();
                break;
            };
            if let Some(value) = self.attribute_value() {
                match (attr_prefix, attr_name) {
                    (None, "xmlns") => self.declare(declared, None, &value),
                    (Some("xmlns"), name) => self.declare(declared, Some(name), &value),
                    (prefix, name) => {
                        let key = prefix.map_or_else(|| name.to_owned(), |p| format!("{p}:{name}"));
                        if attributes.iter().any(|(k, _)| *k == key) {
                            self.fail();
                        } else {
                            attributes.push((key, value));
                        }
                    }
                }
            }
            if self.peek(0) == b'>' || self.rest().starts_with("/>") {
                break;
            }
            if !self.skip_blanks() {
                self.fail();
                break;
            }
        }
        let bound = prefix == Some("xml")
            || self
                .namespaces
                .iter()
                .rev()
                .find(|(p, _)| p.as_deref() == prefix)
                .is_some_and(|(_, bound)| *bound);
        let node = self.append(Node::Element {
            // 前缀没有声明时，整个带前缀的名称就是本地名。
            name: match prefix.filter(|_| !bound) {
                Some(prefix) => format!("{prefix}:{local}"),
                None => local.to_owned(),
            },
            namespaced: bound,
            attributes,
            children: Vec::new(),
        });
        if self.tree.root.is_none() {
            self.tree.root = Some(node);
            self.stopped = self.first_only;
        }
        self.open.push(Open {
            node,
            prefix: prefix.map(str::to_owned),
            name: local.to_owned(),
            namespaces: self.namespaces.len() - declared,
        });
        if self.rest().starts_with("/>") {
            self.at += 2;
            self.pop();
            return false;
        }
        if self.peek(0) == b'>' {
            self.at += 1;
            return true;
        }
        self.fail();
        self.pop();
        false
    }

    /// 登记命名空间声明；同一标签内重复或不允许的声明忽略。
    fn declare(&mut self, first: usize, prefix: Option<&str>, uri: &str) {
        let reserved = matches!(prefix, Some("xml" | "xmlns"))
            || matches!(
                uri,
                "http://www.w3.org/XML/1998/namespace" | "http://www.w3.org/2000/xmlns/"
            )
            || (prefix.is_some() && uri.is_empty());
        let duplicate = self.namespaces[first..]
            .iter()
            .any(|(p, _)| p.as_deref() == prefix);
        if reserved {
            return;
        }
        if duplicate {
            self.fail();
        } else {
            self.namespaces
                .push((prefix.map(str::to_owned), !uri.is_empty()));
        }
    }

    /// `= "值"`；写法错误时为 `None`，停在出错处。
    fn attribute_value(&mut self) -> Option<String> {
        self.skip_blanks();
        if self.peek(0) != b'=' {
            self.fail();
            return None;
        }
        self.at += 1;
        self.skip_blanks();
        let quote = self.peek(0);
        if !matches!(quote, b'"' | b'\'') {
            self.fail();
            return None;
        }
        self.at += 1;
        let mut out = String::new();
        loop {
            let Some(c) = self.rest().chars().next() else {
                self.fail();
                return None;
            };
            match c {
                _ if c == char::from(quote) => {
                    self.at += 1;
                    return Some(out);
                }
                '&' if self.peek(1) == b'#' => {
                    out.push(self.char_reference()?);
                }
                '&' => {
                    if let Some(name) = self.entity_name() {
                        match predefined(name) {
                            Some(text) => out.push_str(text),
                            None => self.undeclared(),
                        }
                    }
                }
                '\r' | '\n' | '\t' | ' ' => {
                    out.push(' ');
                    self.at += if self.rest().starts_with("\r\n") {
                        2
                    } else {
                        1
                    };
                }
                _ => {
                    if c == '<' {
                        self.fail();
                    }
                    if is_xml_char(c) {
                        out.push(c);
                    } else {
                        self.fail();
                        out.push('\u{FFFD}');
                    }
                    self.at += c.len_utf8();
                }
            }
        }
    }

    /// `&#…;`；写法错误时为 `None`。非法字符仍原样返回（同 libxml2）。
    fn char_reference(&mut self) -> Option<char> {
        self.at += 2;
        let radix = if self.peek(0) == b'x' {
            self.at += 1;
            16
        } else {
            10
        };
        let mut value = 0_u32;
        while self.peek(0) != b';' {
            let Some(digit) = char::from(self.peek(0)).to_digit(radix) else {
                self.fail();
                return None;
            };
            value = (value * radix + digit).min(0x11_0000);
            self.at += 1;
        }
        self.at += 1;
        if value == 0 {
            self.fail();
            return None;
        }
        let c = match value {
            0xD800..=0xDFFF => BROKEN,
            _ => char::from_u32(value).unwrap_or('\u{FFFD}'),
        };
        if !char::from_u32(value).is_some_and(is_xml_char) {
            self.fail();
        }
        Some(c)
    }

    /// `&名称;`；缺少名称或分号时为 `None`，已读过的部分不退回。
    fn entity_name(&mut self) -> Option<&'a str> {
        self.at += 1;
        let name = self.name();
        if name.is_none() || self.peek(0) != b';' {
            self.fail();
            return None;
        }
        self.at += 1;
        name
    }

    fn undeclared(&mut self) {
        if !self.external_subset {
            self.fail();
        }
    }

    fn reference(&mut self) {
        if self.peek(1) == b'#' {
            if let Some(c) = self.char_reference() {
                self.append_text(c.encode_utf8(&mut [0; 4]));
            }
            return;
        }
        let Some(name) = self.entity_name() else {
            return;
        };
        match predefined(name) {
            Some(text) if self.well_formed => self.append_text(text),
            Some(_) => {}
            None => {
                self.undeclared();
                self.append_other();
            }
        }
    }

    /// 文本（`xmlParseCharDataInternal`）：先走 ASCII 快速通道，遇到其他字符转入逐字符处理。
    fn characters(&mut self) {
        let mut scan = self.at;
        loop {
            while matches!(self.byte(scan), b' ' | b'\n') {
                scan += 1;
            }
            loop {
                while is_plain(self.byte(scan)) || self.byte(scan) == b'\n' {
                    scan += 1;
                }
                if self.byte(scan) != b']' {
                    break;
                }
                if self.bytes[scan..].starts_with(b"]]>") {
                    // 快速通道遇到孤立的 `]]>` 时，本段尚未提交的文本丢失（同 libxml2）。
                    self.fail();
                    self.at = scan + 1;
                    return;
                }
                scan += 1;
            }
            if scan > self.at {
                let text = &self.text[self.at..scan];
                self.at = scan;
                self.append_text(text);
            }
            if self.bytes[scan..].starts_with(b"\r\n") {
                self.at = scan + 1;
                scan += 2;
            } else if matches!(self.byte(scan), b'<' | b'&') {
                return;
            }
            if !matches!(self.byte(scan), 0x20..=0x7F | b'\t' | b'\n') {
                break;
            }
        }
        self.characters_slow();
    }

    fn characters_slow(&mut self) {
        let mut out = String::new();
        while let Some((c, len)) = self.current() {
            if matches!(c, '<' | '&') {
                break;
            }
            if !is_xml_char(c) {
                // 跳过一个非法字符后重新开始。
                self.fail();
                self.at += len;
                break;
            }
            if self.rest().starts_with("]]>") {
                self.fail();
            }
            out.push(c);
            self.at += len;
        }
        self.append_text(&out);
    }
}

/// `version` 必填，`encoding` 与 `standalone` 可选，且顺序固定。
fn valid_declaration(body: &str) -> bool {
    let mut rest = body;
    let mut keys = ["version", "encoding", "standalone"].iter();
    let mut first = true;
    while !rest
        .trim_matches(|c: char| c.is_ascii_whitespace())
        .is_empty()
    {
        let trimmed = rest.trim_start_matches([' ', '\t', '\r', '\n']);
        if trimmed.len() == rest.len() {
            return false;
        }
        let Some((key, value)) = trimmed.split_once('=') else {
            return false;
        };
        let key = key.trim_end();
        if !keys.any(|k| *k == key) || (first && key != "version") {
            return false;
        }
        first = false;
        let value = value.trim_start_matches([' ', '\t', '\r', '\n']);
        let Some(quote) = value.chars().next().filter(|c| matches!(c, '"' | '\'')) else {
            return false;
        };
        let Some(end) = value[1..].find(quote) else {
            return false;
        };
        rest = &value[end + 2..];
    }
    !first
}
