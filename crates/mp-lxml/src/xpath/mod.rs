//! `XPath` 1.0：语法见 `parse`，求值见 `eval`。

mod eval;
mod parse;

pub use eval::Value;

use crate::tree::{DOCUMENT, Node};

/// `XPath` 语法或求值错误（`lxml.etree.XPathError`）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum XPathError {
    /// 表达式不合法。
    #[error("Invalid expression")]
    Syntax,
    /// 引用了没有提供的变量。
    #[error("Undefined variable")]
    UndefinedVariable,
    /// 函数未注册。
    #[error("Unregistered function")]
    UnknownFunction,
    /// 参数个数不对。
    #[error("Invalid number of arguments")]
    Arity,
    /// 需要节点集的地方不是节点集。
    #[error("Invalid type")]
    InvalidType,
}

/// 编译后的 `XPath` 表达式。
#[derive(Debug, Clone)]
pub struct XPath {
    expression: parse::Expr,
}

impl XPath {
    /// 编译表达式。
    ///
    /// # Errors
    ///
    /// 语法不合法。
    pub fn new(expression: &str) -> Result<Self, XPathError> {
        Ok(Self {
            expression: parse::parse(expression)?,
        })
    }

    /// 以 `node` 为上下文求值；`variables` 是字符串变量。结果里不含文档节点，与 lxml 一致。
    ///
    /// # Errors
    ///
    /// 变量或函数未知、参数个数或类型不符。
    pub fn evaluate<'a>(
        &self,
        node: Node<'a>,
        variables: &[(&str, &str)],
    ) -> Result<Value<'a>, XPathError> {
        let mut value = eval::evaluate(&self.expression, node, variables)?;
        if let Value::Nodes(nodes) = &mut value {
            nodes.retain(|node| node.id != DOCUMENT);
        }
        Ok(value)
    }

    /// 求值为节点集，按文档顺序返回。
    ///
    /// # Errors
    ///
    /// 同 [`XPath::evaluate`]，或结果不是节点集。
    pub fn select<'a>(
        &self,
        node: Node<'a>,
        variables: &[(&str, &str)],
    ) -> Result<Vec<Node<'a>>, XPathError> {
        match self.evaluate(node, variables)? {
            Value::Nodes(nodes) => Ok(nodes),
            _ => Err(XPathError::InvalidType),
        }
    }
}
