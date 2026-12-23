//! 文档树：节点按文档顺序存放在数组里，下标即文档顺序。

use crate::xpath::{Value, XPath, XPathError};

pub(crate) const DOCUMENT: u32 = 0;
const NONE: u32 = u32::MAX;

/// 节点内容。
#[derive(Debug)]
pub(crate) enum Data {
    Document,
    Element {
        name: Box<str>,
        attrs: Vec<(Box<str>, String)>,
    },
    Text(String),
    Comment(String),
}

#[derive(Debug)]
pub(crate) struct Entry {
    pub(crate) data: Data,
    parent: u32,
    first: u32,
    last: u32,
    prev: u32,
    next: u32,
}

/// 解析后的文档。
#[derive(Debug)]
pub struct Document {
    pub(crate) nodes: Vec<Entry>,
}

impl Document {
    pub(crate) fn empty() -> Self {
        Self {
            nodes: vec![Entry {
                data: Data::Document,
                parent: NONE,
                first: NONE,
                last: NONE,
                prev: NONE,
                next: NONE,
            }],
        }
    }

    /// `lxml.etree.HTML(text)`：按 libxml2 的规则解析。没有任何元素（空文本、只有空白或注释）时返回 `None`。
    #[must_use]
    pub fn html(text: &str) -> Option<Self> {
        let document = crate::html::parse(text);
        document.root_id().is_some().then_some(document)
    }

    fn root_id(&self) -> Option<u32> {
        self.children(DOCUMENT)
            .find(|id| matches!(self.nodes[*id as usize].data, Data::Element { .. }))
    }

    /// 根元素。
    ///
    /// # Panics
    ///
    /// 不会发生：[`Document::html`] 只返回有根元素的文档。
    #[must_use]
    pub fn root(&self) -> Node<'_> {
        Node {
            document: self,
            id: self.root_id().expect("文档有根元素"),
            attr: 0,
        }
    }

    /// 在末尾追加节点；调用方保证按文档顺序追加。
    pub(crate) fn append(&mut self, parent: u32, data: Data) -> u32 {
        let id = u32::try_from(self.nodes.len()).expect("节点数在 u32 以内");
        let prev = self.nodes[parent as usize].last;
        self.nodes.push(Entry {
            data,
            parent,
            first: NONE,
            last: NONE,
            prev,
            next: NONE,
        });
        if prev == NONE {
            self.nodes[parent as usize].first = id;
        } else {
            self.nodes[prev as usize].next = id;
        }
        self.nodes[parent as usize].last = id;
        id
    }

    /// 追加文本；前一个子节点也是文本时接在其后。
    pub(crate) fn append_text(&mut self, parent: u32, text: &str) {
        let last = self.nodes[parent as usize].last;
        if last != NONE
            && let Data::Text(existing) = &mut self.nodes[last as usize].data
        {
            existing.push_str(text);
        } else {
            self.append(parent, Data::Text(text.to_owned()));
        }
    }

    fn link(id: u32) -> Option<u32> {
        (id != NONE).then_some(id)
    }

    pub(crate) fn parent(&self, id: u32) -> Option<u32> {
        Self::link(self.nodes[id as usize].parent)
    }

    pub(crate) fn next(&self, id: u32) -> Option<u32> {
        Self::link(self.nodes[id as usize].next)
    }

    pub(crate) fn prev(&self, id: u32) -> Option<u32> {
        Self::link(self.nodes[id as usize].prev)
    }

    pub(crate) fn children(&self, id: u32) -> impl Iterator<Item = u32> {
        std::iter::successors(Self::link(self.nodes[id as usize].first), |id| {
            self.next(*id)
        })
    }

    /// 子树之后的第一个节点下标（子树在数组里连续）。
    pub(crate) fn subtree_end(&self, id: u32) -> u32 {
        let mut current = id;
        loop {
            if let Some(next) = self.next(current) {
                return next;
            }
            match self.parent(current) {
                Some(parent) => current = parent,
                None => return u32::try_from(self.nodes.len()).expect("节点数在 u32 以内"),
            }
        }
    }

    /// 字符串值：文本与注释为自身内容，元素与文档为全部后代文本拼接。
    pub(crate) fn string_value(&self, id: u32) -> String {
        match &self.nodes[id as usize].data {
            Data::Text(text) | Data::Comment(text) => text.clone(),
            Data::Document | Data::Element { .. } => {
                let mut out = String::new();
                for index in id..self.subtree_end(id) {
                    if let Data::Text(text) = &self.nodes[index as usize].data {
                        out.push_str(text);
                    }
                }
                out
            }
        }
    }
}

/// 树上的一个节点：元素、文本、注释或属性。
#[derive(Clone, Copy, Debug)]
pub struct Node<'a> {
    pub(crate) document: &'a Document,
    pub(crate) id: u32,
    /// 属性序号加一；0 表示节点自身。
    pub(crate) attr: u32,
}

impl PartialEq for Node<'_> {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self.document, other.document)
            && (self.id, self.attr) == (other.id, other.attr)
    }
}

impl Eq for Node<'_> {}

impl<'a> Node<'a> {
    fn at(self, id: u32) -> Self {
        Self {
            document: self.document,
            id,
            attr: 0,
        }
    }

    pub(crate) fn data(self) -> &'a Data {
        &self.document.nodes[self.id as usize].data
    }

    /// 是否元素节点。
    #[must_use]
    pub fn is_element(self) -> bool {
        self.attr == 0 && matches!(self.data(), Data::Element { .. })
    }

    /// 元素名（小写）；非元素为空。
    #[must_use]
    pub fn name(self) -> &'a str {
        match self.data() {
            Data::Element { name, .. } if self.attr == 0 => name,
            _ => "",
        }
    }

    /// 属性值（`element.get(name)`）。
    #[must_use]
    pub fn get(self, name: &str) -> Option<&'a str> {
        match self.data() {
            Data::Element { attrs, .. } if self.attr == 0 => attrs
                .iter()
                .find(|(key, _)| &**key == name)
                .map(|(_, value)| value.as_str()),
            _ => None,
        }
    }

    /// 全部属性，按书写次序（`element.attrib.items()`）。
    pub fn attributes(self) -> impl Iterator<Item = (&'a str, &'a str)> {
        let attrs = match self.data() {
            Data::Element { attrs, .. } if self.attr == 0 => attrs.as_slice(),
            _ => &[],
        };
        attrs.iter().map(|(name, value)| (&**name, value.as_str()))
    }

    /// 子元素与注释个数（`len(element)`）。
    #[must_use]
    pub fn child_count(self) -> usize {
        self.children().count()
    }

    /// 子元素与注释（`list(element)`）。
    pub fn children(self) -> impl Iterator<Item = Self> {
        self.document
            .children(self.id)
            .map(move |id| self.at(id))
            .filter(|node| !matches!(node.data(), Data::Text(_)))
    }

    fn text_from(self, first: Option<u32>) -> Option<&'a str> {
        match &self.document.nodes[first? as usize].data {
            Data::Text(text) => Some(text),
            _ => None,
        }
    }

    /// 第一个子节点之前的文本（`element.text`）。
    #[must_use]
    pub fn text(self) -> Option<&'a str> {
        self.text_from(self.document.children(self.id).next())
    }

    /// 紧跟在元素之后的文本（`element.tail`）。
    #[must_use]
    pub fn tail(self) -> Option<&'a str> {
        self.text_from(self.document.next(self.id))
    }

    /// 父元素（`element.getparent()`）。
    #[must_use]
    pub fn parent(self) -> Option<Self> {
        self.document
            .parent(self.id)
            .filter(|id| *id != DOCUMENT)
            .map(|id| self.at(id))
    }

    /// 字符串值（`element.xpath("string(.)")`）；属性为属性值。
    #[must_use]
    pub fn string(self) -> String {
        if self.attr == 0 {
            return self.document.string_value(self.id);
        }
        match self.data() {
            Data::Element { attrs, .. } => attrs[self.attr as usize - 1].1.clone(),
            _ => String::new(),
        }
    }

    /// 对节点求值 `XPath`（`element.xpath(expression)`）。
    ///
    /// # Errors
    ///
    /// 表达式不合法，或求值时类型不符。
    pub fn xpath(self, expression: &str) -> Result<Value<'a>, XPathError> {
        XPath::new(expression)?.evaluate(self, &[])
    }

    /// 求值结果为节点集的 `XPath`；按文档顺序返回。
    ///
    /// # Errors
    ///
    /// 同 [`Node::xpath`]，或结果不是节点集。
    pub fn select(self, expression: &str) -> Result<Vec<Self>, XPathError> {
        XPath::new(expression)?.select(self, &[])
    }

    /// 求值结果为文本或属性节点集的 `XPath`；返回各节点的字符串值。
    ///
    /// # Errors
    ///
    /// 同 [`Node::select`]。
    pub fn strings(self, expression: &str) -> Result<Vec<String>, XPathError> {
        Ok(self
            .select(expression)?
            .into_iter()
            .map(Self::string)
            .collect())
    }
}
