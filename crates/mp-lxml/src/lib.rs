//! Python `lxml` 的最小替代：按 libxml2 的规则把 HTML 解析成树，并在树上求值 `XPath` 1.0。
//!
//! 站点用户数据、RSS 与登录表单的 Python 实现都建立在 `lxml` 上，查询写法依赖 libxml2 的树形：
//! 不自动补 `tbody`，不把表格里的杂散内容移到表外，`noscript` 按普通元素处理。`html5ever` 的树在这些
//! 地方都不同，照搬 `XPath` 会得到不同结果，所以这里按 libxml2 2.14（`lxml` 6.1 自带的版本）的规则建树。
//!
//! - [`Document::html`]：`lxml.etree.HTML(text)`。
//! - [`Node`]：元素、文本与属性的只读视图，方法名对应 `lxml` 的 `text`、`tail`、`get` 等。
//! - [`XPath`]：`XPath` 1.0 表达式，支持全部轴（命名空间轴除外）、谓词、核心函数库与变量。
//!
//! 与 `lxml` 的差异：不保留 DOCTYPE；不支持命名空间。

mod html;
mod tree;
mod xpath;

pub use tree::{Document, Node};
pub use xpath::{Value, XPath, XPathError};
