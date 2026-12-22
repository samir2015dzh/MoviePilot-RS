//! `XPath` 1.0 的求值。

use super::XPathError;
use super::parse::{Axis, Expr, Op, Start, Step, Test};
use crate::tree::{DOCUMENT, Data, Document, Node};

/// 求值结果。
#[derive(Debug, Clone, PartialEq)]
pub enum Value<'a> {
    /// 节点集，按文档顺序且不重复。
    Nodes(Vec<Node<'a>>),
    /// 布尔值。
    Boolean(bool),
    /// 数字。
    Number(f64),
    /// 字符串。
    Text(String),
}

impl Value<'_> {
    /// `boolean()` 转换。
    #[must_use]
    pub fn boolean(&self) -> bool {
        match self {
            Self::Nodes(nodes) => !nodes.is_empty(),
            Self::Boolean(value) => *value,
            Self::Number(value) => *value != 0.0 && !value.is_nan(),
            Self::Text(value) => !value.is_empty(),
        }
    }

    /// `string()` 转换：节点集取第一个节点的字符串值。
    #[must_use]
    pub fn string(&self) -> String {
        match self {
            Self::Nodes(nodes) => nodes.first().map_or_else(String::new, |node| node.string()),
            Self::Boolean(value) => value.to_string(),
            Self::Number(value) => format_number(*value),
            Self::Text(value) => value.clone(),
        }
    }

    /// `number()` 转换；无法解析时为 `NaN`。
    #[must_use]
    pub fn number(&self) -> f64 {
        match self {
            Self::Number(value) => *value,
            Self::Boolean(value) => f64::from(u8::from(*value)),
            _ => parse_number(&self.string()),
        }
    }
}

fn is_blank(ch: char) -> bool {
    matches!(ch, ' ' | '\t' | '\r' | '\n')
}

fn parse_number(text: &str) -> f64 {
    let text = text.trim_matches(is_blank);
    let digits = text.strip_prefix('-').unwrap_or(text);
    let valid = digits.contains(|ch: char| ch.is_ascii_digit())
        && digits.chars().all(|ch| ch.is_ascii_digit() || ch == '.');
    if valid {
        text.parse().unwrap_or(f64::NAN)
    } else {
        f64::NAN
    }
}

fn format_number(value: f64) -> String {
    if value.is_nan() {
        "NaN".to_owned()
    } else if value.is_infinite() {
        if value > 0.0 { "Infinity" } else { "-Infinity" }.to_owned()
    } else if value == 0.0 {
        "0".to_owned()
    } else {
        value.to_string()
    }
}

struct Scope<'v> {
    variables: &'v [(&'v str, &'v str)],
}

#[derive(Clone, Copy)]
struct Context<'a> {
    node: Node<'a>,
    position: usize,
    size: usize,
}

pub(super) fn evaluate<'a>(
    expression: &Expr,
    node: Node<'a>,
    variables: &[(&str, &str)],
) -> Result<Value<'a>, XPathError> {
    let context = Context {
        node,
        position: 1,
        size: 1,
    };
    Scope { variables }.eval(expression, context)
}

#[allow(clippy::cast_precision_loss)] // 节点数远小于 2^52
fn count(value: usize) -> f64 {
    value as f64
}

impl Scope<'_> {
    fn eval<'a>(&self, expression: &Expr, context: Context<'a>) -> Result<Value<'a>, XPathError> {
        Ok(match expression {
            Expr::Literal(text) => Value::Text(text.clone()),
            Expr::Number(number) => Value::Number(*number),
            Expr::Variable(name) => self
                .variables
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| Value::Text((*value).to_owned()))
                .ok_or(XPathError::UndefinedVariable)?,
            Expr::Negate(inner) => Value::Number(-self.eval(inner, context)?.number()),
            Expr::Binary(op, left, right) => self.binary(*op, left, right, context)?,
            Expr::Call(name, arguments) => self.call(name, arguments, context)?,
            Expr::Filter(inner, predicates) => {
                let mut nodes = self.nodes(inner, context)?;
                for predicate in predicates {
                    nodes = self.filter(nodes, predicate)?;
                }
                Value::Nodes(nodes)
            }
            Expr::Path(start, steps) => {
                let mut nodes = match start {
                    Start::Context => vec![context.node],
                    Start::Root => vec![Node {
                        id: DOCUMENT,
                        attr: 0,
                        ..context.node
                    }],
                    Start::Expr(inner) => self.nodes(inner, context)?,
                };
                for step in steps {
                    nodes = self.step(&nodes, step)?;
                }
                Value::Nodes(nodes)
            }
        })
    }

    fn nodes<'a>(
        &self,
        expression: &Expr,
        context: Context<'a>,
    ) -> Result<Vec<Node<'a>>, XPathError> {
        match self.eval(expression, context)? {
            Value::Nodes(nodes) => Ok(nodes),
            _ => Err(XPathError::InvalidType),
        }
    }

    /// 谓词：数字按位置比较，其余转布尔。`nodes` 按轴方向排列。
    fn filter<'a>(
        &self,
        nodes: Vec<Node<'a>>,
        predicate: &Expr,
    ) -> Result<Vec<Node<'a>>, XPathError> {
        let size = nodes.len();
        let mut kept = Vec::new();
        for (index, node) in nodes.into_iter().enumerate() {
            let position = index + 1;
            let context = Context {
                node,
                position,
                size,
            };
            let keep = match self.eval(predicate, context)? {
                #[allow(clippy::float_cmp)] // 位置谓词要求精确相等
                Value::Number(number) => number == count(position),
                other => other.boolean(),
            };
            if keep {
                kept.push(node);
            }
        }
        Ok(kept)
    }

    fn step<'a>(&self, contexts: &[Node<'a>], step: &Step) -> Result<Vec<Node<'a>>, XPathError> {
        let mut out = Vec::new();
        for node in contexts {
            let mut nodes: Vec<Node<'a>> = axis_nodes(*node, step.axis)
                .into_iter()
                .filter(|node| matches(*node, step))
                .collect();
            for predicate in &step.predicates {
                nodes = self.filter(nodes, predicate)?;
            }
            out.append(&mut nodes);
        }
        sort(&mut out);
        Ok(out)
    }

    fn binary<'a>(
        &self,
        op: Op,
        left: &Expr,
        right: &Expr,
        context: Context<'a>,
    ) -> Result<Value<'a>, XPathError> {
        if matches!(op, Op::And | Op::Or) {
            let first = self.eval(left, context)?.boolean();
            return Ok(Value::Boolean(if first == (op == Op::Or) {
                first
            } else {
                self.eval(right, context)?.boolean()
            }));
        }
        if op == Op::Union {
            let mut nodes = self.nodes(left, context)?;
            nodes.append(&mut self.nodes(right, context)?);
            sort(&mut nodes);
            return Ok(Value::Nodes(nodes));
        }
        let left = self.eval(left, context)?;
        let right = self.eval(right, context)?;
        let (a, b) = (left.number(), right.number());
        Ok(match op {
            Op::Add => Value::Number(a + b),
            Op::Sub => Value::Number(a - b),
            Op::Mul => Value::Number(a * b),
            Op::Div => Value::Number(a / b),
            Op::Mod => Value::Number(a % b),
            _ => Value::Boolean(compare(op, &left, &right)),
        })
    }

    fn call<'a>(
        &self,
        name: &str,
        arguments: &[Expr],
        context: Context<'a>,
    ) -> Result<Value<'a>, XPathError> {
        let (least, most) = arity(name).ok_or(XPathError::UnknownFunction)?;
        if arguments.len() < least || arguments.len() > most {
            return Err(XPathError::Arity);
        }
        let mut values = Vec::with_capacity(arguments.len());
        for argument in arguments {
            values.push(self.eval(argument, context)?);
        }
        // 省略参数时作用于上下文节点。
        let first = values
            .first()
            .cloned()
            .unwrap_or_else(|| Value::Nodes(vec![context.node]));
        let text = |index: usize| values.get(index).map_or_else(String::new, Value::string);
        let node_set = || match &first {
            Value::Nodes(nodes) => Ok(nodes.clone()),
            _ => Err(XPathError::InvalidType),
        };
        Ok(match name {
            "last" => Value::Number(count(context.size)),
            "position" => Value::Number(count(context.position)),
            "count" => Value::Number(count(node_set()?.len())),
            "name" | "local-name" => Value::Text(
                node_set()?
                    .first()
                    .map_or_else(String::new, |node| node_name(*node)),
            ),
            "string" => Value::Text(first.string()),
            "concat" => Value::Text(values.iter().map(Value::string).collect()),
            "starts-with" => Value::Boolean(text(0).starts_with(&text(1))),
            "contains" => Value::Boolean(text(0).contains(&text(1))),
            "substring-before" => Value::Text(
                text(0)
                    .split_once(&text(1))
                    .map_or_else(String::new, |(before, _)| before.to_owned()),
            ),
            "substring-after" => Value::Text(
                text(0)
                    .split_once(&text(1))
                    .map_or_else(String::new, |(_, after)| after.to_owned()),
            ),
            "substring" => Value::Text(substring(&text(0), values[1].number(), values.get(2))),
            "string-length" => Value::Number(count(first.string().chars().count())),
            "normalize-space" => Value::Text(
                first
                    .string()
                    .split(is_blank)
                    .filter(|part| !part.is_empty())
                    .collect::<Vec<_>>()
                    .join(" "),
            ),
            "translate" => Value::Text(translate(&text(0), &text(1), &text(2))),
            "boolean" => Value::Boolean(first.boolean()),
            "not" => Value::Boolean(!first.boolean()),
            "true" => Value::Boolean(true),
            "false" => Value::Boolean(false),
            "number" => Value::Number(first.number()),
            "sum" => Value::Number(
                node_set()?
                    .iter()
                    .map(|node| parse_number(&node.string()))
                    .sum(),
            ),
            "floor" => Value::Number(first.number().floor()),
            "ceiling" => Value::Number(first.number().ceil()),
            _ => Value::Number(round(first.number())),
        })
    }
}

/// 函数的参数个数范围；未知函数为 `None`。
fn arity(name: &str) -> Option<(usize, usize)> {
    Some(match name {
        "last" | "position" | "true" | "false" => (0, 0),
        "name" | "local-name" | "string" | "string-length" | "normalize-space" | "number" => (0, 1),
        "count" | "boolean" | "not" | "sum" | "floor" | "ceiling" | "round" => (1, 1),
        "starts-with" | "contains" | "substring-before" | "substring-after" => (2, 2),
        "concat" => (2, usize::MAX),
        "substring" => (2, 3),
        "translate" => (3, 3),
        _ => return None,
    })
}

/// `round()`：恰好一半时向正无穷取整。
fn round(value: f64) -> f64 {
    if value.is_finite() {
        (value + 0.5).floor()
    } else {
        value
    }
}

fn substring(text: &str, start: f64, length: Option<&Value<'_>>) -> String {
    let start = round(start);
    let end = length.map_or(f64::INFINITY, |length| start + round(length.number()));
    text.chars()
        .enumerate()
        .filter(|(index, _)| {
            let position = count(index + 1);
            position >= start && position < end
        })
        .map(|(_, ch)| ch)
        .collect()
}

fn translate(text: &str, from: &str, to: &str) -> String {
    let to: Vec<char> = to.chars().collect();
    text.chars()
        .filter_map(
            |ch| match from.chars().position(|candidate| candidate == ch) {
                Some(index) => to.get(index).copied(),
                None => Some(ch),
            },
        )
        .collect()
}

fn node_name(node: Node<'_>) -> String {
    match node.data() {
        Data::Element { name, attrs } => {
            if node.attr == 0 {
                name.to_string()
            } else {
                attrs[node.attr as usize - 1].0.to_string()
            }
        }
        _ => String::new(),
    }
}

fn sort(nodes: &mut Vec<Node<'_>>) {
    nodes.sort_unstable_by_key(|node| (node.id, node.attr));
    nodes.dedup();
}

#[allow(clippy::float_cmp)] // XPath 的数字比较就是精确比较
fn compare_numbers(op: Op, a: f64, b: f64) -> bool {
    match op {
        Op::Eq => a == b,
        Op::Ne => a != b,
        Op::Lt => a < b,
        Op::Le => a <= b,
        Op::Gt => a > b,
        _ => a >= b,
    }
}

/// 比较运算；节点集参与时，任一节点满足即为真。
fn compare(op: Op, left: &Value<'_>, right: &Value<'_>) -> bool {
    let equality = matches!(op, Op::Eq | Op::Ne);
    match (left, right) {
        (Value::Nodes(a), Value::Nodes(b)) => {
            let b: Vec<String> = b.iter().map(|node| node.string()).collect();
            a.iter().any(|node| {
                let text = node.string();
                b.iter().any(|other| {
                    if equality {
                        (text == *other) == (op == Op::Eq)
                    } else {
                        compare_numbers(op, parse_number(&text), parse_number(other))
                    }
                })
            })
        }
        (Value::Nodes(_), Value::Boolean(_)) | (Value::Boolean(_), Value::Nodes(_)) => {
            let number = |value: &Value<'_>| f64::from(u8::from(value.boolean()));
            compare_numbers(op, number(left), number(right))
        }
        (Value::Nodes(nodes), other) => nodes
            .iter()
            .any(|node| compare(op, &Value::Text(node.string()), other)),
        (other, Value::Nodes(nodes)) => nodes
            .iter()
            .any(|node| compare(op, other, &Value::Text(node.string()))),
        _ if equality => {
            let equal = match (left, right) {
                (Value::Boolean(_), _) | (_, Value::Boolean(_)) => {
                    left.boolean() == right.boolean()
                }
                (Value::Number(_), _) | (_, Value::Number(_)) => {
                    return compare_numbers(op, left.number(), right.number());
                }
                _ => left.string() == right.string(),
            };
            equal == (op == Op::Eq)
        }
        _ => compare_numbers(op, left.number(), right.number()),
    }
}

fn matches(node: Node<'_>, step: &Step) -> bool {
    if node.attr > 0 {
        return match &step.test {
            Test::Any | Test::Node => true,
            Test::Name(name) => node_name(node) == *name,
            _ => false,
        };
    }
    match (&step.test, node.data()) {
        (Test::Node, _)
        | (Test::Any, Data::Element { .. })
        | (Test::Text, Data::Text(_))
        | (Test::Comment, Data::Comment(_)) => true,
        (Test::Name(expected), Data::Element { name, .. }) => **name == **expected,
        _ => false,
    }
}

/// 轴上的节点，按轴的方向排列（反向轴由近到远）。
fn axis_nodes<'a>(node: Node<'a>, axis: Axis) -> Vec<Node<'a>> {
    let document: &'a Document = node.document;
    let at = |id: u32| Node {
        document,
        id,
        attr: 0,
    };
    let chain = |first: Option<u32>, next: &dyn Fn(u32) -> Option<u32>| -> Vec<Node<'a>> {
        std::iter::successors(first, |id| next(*id))
            .map(at)
            .collect()
    };
    if node.attr > 0 {
        // 属性没有子节点与兄弟，父节点是所属元素。
        return match axis {
            Axis::SelfNode | Axis::DescendantOrSelf => vec![node],
            Axis::Parent => vec![at(node.id)],
            Axis::Ancestor => chain(Some(node.id), &|id| document.parent(id)),
            Axis::AncestorOrSelf => {
                let mut nodes = vec![node];
                nodes.append(&mut chain(Some(node.id), &|id| document.parent(id)));
                nodes
            }
            Axis::Following => (node.id + 1..document.nodes.len_u32()).map(at).collect(),
            Axis::Preceding => axis_nodes(at(node.id), Axis::Preceding),
            _ => Vec::new(),
        };
    }
    match axis {
        Axis::SelfNode => vec![node],
        Axis::Parent => document.parent(node.id).map(at).into_iter().collect(),
        Axis::Ancestor => chain(document.parent(node.id), &|id| document.parent(id)),
        Axis::AncestorOrSelf => chain(Some(node.id), &|id| document.parent(id)),
        Axis::Child => document.children(node.id).map(at).collect(),
        Axis::Descendant => (node.id + 1..document.subtree_end(node.id))
            .map(at)
            .collect(),
        Axis::DescendantOrSelf => (node.id..document.subtree_end(node.id)).map(at).collect(),
        Axis::Following => (document.subtree_end(node.id)..document.nodes.len_u32())
            .map(at)
            .collect(),
        Axis::Preceding => {
            let ancestors: Vec<u32> =
                std::iter::successors(Some(node.id), |id| document.parent(*id)).collect();
            (0..node.id)
                .rev()
                .filter(|id| !ancestors.contains(id))
                .map(at)
                .collect()
        }
        Axis::FollowingSibling => chain(document.next(node.id), &|id| document.next(id)),
        Axis::PrecedingSibling => chain(document.prev(node.id), &|id| document.prev(id)),
        Axis::Attribute => match node.data() {
            Data::Element { attrs, .. } => (1..=attrs.len())
                .map(|index| Node {
                    attr: u32::try_from(index).expect("属性个数在 u32 以内"),
                    ..node
                })
                .collect(),
            _ => Vec::new(),
        },
    }
}

trait LenU32 {
    fn len_u32(&self) -> u32;
}

impl<T> LenU32 for Vec<T> {
    fn len_u32(&self) -> u32 {
        u32::try_from(self.len()).expect("节点数在 u32 以内")
    }
}
