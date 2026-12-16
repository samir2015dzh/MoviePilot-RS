//! NFO 用的极简 XML 文档：构造方式同 `DomUtils.add_node`，输出逐字节同 Python
//! `minidom.Document.toprettyxml(indent="  ", encoding="utf-8")`。
//!
//! 输出规则（minidom `writexml`）：声明行 `<?xml version="1.0" encoding="utf-8"?>`；元素按层级缩进两格；
//! 只有一个文本或 CDATA 子节点时内联输出，没有子节点时写成 `<tag/>`；属性按首次设置的顺序输出
//! （重复设置只改值），属性值转义 `& < > "` 与制表、回车、换行，文本只转义 `& < >`；
//! CDATA 内容含 `]]>` 时序列化失败（Python `ValueError`）。

use crate::error::PyError;

/// 子节点。
#[derive(Debug, Clone, PartialEq, Eq)]
enum Node {
    Element(Element),
    Text(String),
    CData(String),
}

/// XML 元素。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Element {
    tag: String,
    attrs: Vec<(String, String)>,
    children: Vec<Node>,
}

impl Element {
    /// 新元素。
    #[must_use]
    pub fn new(tag: &str) -> Self {
        Self {
            tag: tag.to_owned(),
            attrs: Vec::new(),
            children: Vec::new(),
        }
    }

    /// `DomUtils.add_node(doc, self, name, value)`：追加子元素；`value` 为 `None` 时不加文本节点
    /// （输出 `<name/>`），空串时输出 `<name></name>`。返回新元素。
    pub fn add(&mut self, name: &str, value: Option<String>) -> &mut Element {
        let mut node = Element::new(name);
        if let Some(text) = value {
            node.children.push(Node::Text(text));
        }
        self.children.push(Node::Element(node));
        match self.children.last_mut() {
            Some(Node::Element(element)) => element,
            _ => unreachable!("刚追加的是元素"),
        }
    }

    /// 追加带文本的子元素（`add(name, Some(text))`）。
    pub fn add_text(&mut self, name: &str, text: impl Into<String>) -> &mut Element {
        self.add(name, Some(text.into()))
    }

    /// 追加只含一个 CDATA 节点的子元素（`plot`/`outline`）。
    pub fn add_cdata(&mut self, name: &str, data: impl Into<String>) -> &mut Element {
        let node = self.add(name, None);
        node.children.push(Node::CData(data.into()));
        node
    }

    /// `setAttribute`：已有同名属性时原位改值。
    pub fn set_attr(&mut self, name: &str, value: impl Into<String>) -> &mut Self {
        let value = value.into();
        if let Some(slot) = self.attrs.iter_mut().find(|(key, _)| key == name) {
            slot.1 = value;
        } else {
            self.attrs.push((name.to_owned(), value));
        }
        self
    }

    fn write(&self, out: &mut String, indent: &str) -> Result<(), PyError> {
        out.push_str(indent);
        out.push('<');
        out.push_str(&self.tag);
        for (name, value) in &self.attrs {
            out.push(' ');
            out.push_str(name);
            out.push_str("=\"");
            escape(out, value, true);
            out.push('"');
        }
        if self.children.is_empty() {
            out.push_str("/>\n");
            return Ok(());
        }
        out.push('>');
        if let [single @ (Node::Text(_) | Node::CData(_))] = self.children.as_slice() {
            write_node(single, out, "", "")?;
        } else {
            out.push('\n');
            let child_indent = format!("{indent}  ");
            for child in &self.children {
                write_node(child, out, &child_indent, "\n")?;
            }
            out.push_str(indent);
        }
        out.push_str("</");
        out.push_str(&self.tag);
        out.push_str(">\n");
        Ok(())
    }
}

fn write_node(node: &Node, out: &mut String, indent: &str, newl: &str) -> Result<(), PyError> {
    match node {
        Node::Element(element) => element.write(out, indent),
        Node::Text(text) => {
            escape(out, &format!("{indent}{text}{newl}"), false);
            Ok(())
        }
        Node::CData(data) => {
            if data.contains("]]>") {
                return Err(PyError::value("']]>' not allowed in a CDATA section"));
            }
            out.push_str("<![CDATA[");
            out.push_str(data);
            out.push_str("]]>");
            Ok(())
        }
    }
}

/// minidom `_write_data`。
fn escape(out: &mut String, text: &str, attr: bool) {
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' if attr => out.push_str("&quot;"),
            '\r' if attr => out.push_str("&#13;"),
            '\n' if attr => out.push_str("&#10;"),
            '\t' if attr => out.push_str("&#9;"),
            other => out.push(other),
        }
    }
}

/// 只有一个根元素的文档。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Document {
    root: Element,
}

impl Document {
    /// 以 `tag` 为根元素的新文档。
    #[must_use]
    pub fn new(tag: &str) -> Self {
        Self {
            root: Element::new(tag),
        }
    }

    /// 根元素。
    pub fn root(&mut self) -> &mut Element {
        &mut self.root
    }

    /// `toprettyxml(indent="  ", encoding="utf-8").decode("utf-8")`。
    pub fn to_pretty_xml(&self) -> Result<String, PyError> {
        let mut out = String::from("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n");
        self.root.write(&mut out, "")?;
        Ok(out)
    }
}
