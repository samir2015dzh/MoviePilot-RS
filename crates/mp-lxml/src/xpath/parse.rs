//! `XPath` 1.0 的词法与语法。

use super::XPathError;

/// 轴。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Axis {
    Ancestor,
    AncestorOrSelf,
    Attribute,
    Child,
    Descendant,
    DescendantOrSelf,
    Following,
    FollowingSibling,
    Parent,
    Preceding,
    PrecedingSibling,
    SelfNode,
}

/// 节点测试。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Test {
    Any,
    Name(String),
    Node,
    Text,
    Comment,
    ProcessingInstruction,
}

#[derive(Debug, Clone)]
pub(super) struct Step {
    pub(super) axis: Axis,
    pub(super) test: Test,
    pub(super) predicates: Vec<Expr>,
}

/// 路径的起点。
#[derive(Debug, Clone)]
pub(super) enum Start {
    Root,
    Context,
    Expr(Box<Expr>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Op {
    Or,
    And,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Union,
}

#[derive(Debug, Clone)]
pub(super) enum Expr {
    Binary(Op, Box<Expr>, Box<Expr>),
    Negate(Box<Expr>),
    Literal(String),
    Number(f64),
    Variable(String),
    Call(String, Vec<Expr>),
    Filter(Box<Expr>, Vec<Expr>),
    Path(Start, Vec<Step>),
}

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Symbol(&'static str),
    Name(String),
    Literal(String),
    Number(f64),
    Variable(String),
}

/// 长的符号在前，避免被短的截断。
const SYMBOLS: [&str; 22] = [
    "//", "::", "..", "!=", "<=", ">=", "(", ")", "[", "]", ".", "@", ",", "/", "|", "+", "-", "=",
    "<", ">", "*", "$",
];

fn is_name_char(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.')
}

fn name_length(text: &str) -> usize {
    if !text.starts_with(|ch: char| ch.is_alphabetic() || ch == '_') {
        return 0;
    }
    text.find(|ch| !is_name_char(ch)).unwrap_or(text.len())
}

fn tokenize(source: &str) -> Result<Vec<Token>, XPathError> {
    let mut tokens = Vec::new();
    let mut rest = source;
    loop {
        rest = rest.trim_start_matches([' ', '\t', '\r', '\n']);
        let Some(first) = rest.chars().next() else {
            return Ok(tokens);
        };
        if first == '"' || first == '\'' {
            let end = rest[1..].find(first).ok_or(XPathError::Syntax)?;
            tokens.push(Token::Literal(rest[1..=end].to_owned()));
            rest = &rest[end + 2..];
            continue;
        }
        let after_dot = rest.strip_prefix('.').unwrap_or(rest);
        if after_dot.starts_with(|ch: char| ch.is_ascii_digit()) {
            let whole = rest
                .find(|ch: char| !ch.is_ascii_digit())
                .unwrap_or(rest.len());
            let end = match rest[whole..].strip_prefix('.') {
                Some(tail) => {
                    whole
                        + 1
                        + tail
                            .find(|ch: char| !ch.is_ascii_digit())
                            .unwrap_or(tail.len())
                }
                None => whole,
            };
            tokens.push(Token::Number(
                rest[..end].parse().map_err(|_| XPathError::Syntax)?,
            ));
            rest = &rest[end..];
            continue;
        }
        let length = name_length(rest);
        if length > 0 {
            tokens.push(Token::Name(rest[..length].to_owned()));
            rest = &rest[length..];
            continue;
        }
        let symbol = SYMBOLS
            .into_iter()
            .find(|symbol| rest.starts_with(symbol))
            .ok_or(XPathError::Syntax)?;
        rest = &rest[symbol.len()..];
        if symbol == "$" {
            let length = name_length(rest);
            if length == 0 {
                return Err(XPathError::Syntax);
            }
            tokens.push(Token::Variable(rest[..length].to_owned()));
            rest = &rest[length..];
        } else {
            tokens.push(Token::Symbol(symbol));
        }
    }
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
}

pub(super) fn parse(source: &str) -> Result<Expr, XPathError> {
    let mut parser = Parser {
        tokens: tokenize(source)?,
        pos: 0,
    };
    let expression = parser.binary(0)?;
    if parser.pos == parser.tokens.len() {
        Ok(expression)
    } else {
        Err(XPathError::Syntax)
    }
}

/// 二元运算的优先级，从低到高。
const LEVELS: [&[(&str, Op)]; 6] = [
    &[("or", Op::Or)],
    &[("and", Op::And)],
    &[("=", Op::Eq), ("!=", Op::Ne)],
    &[("<=", Op::Le), (">=", Op::Ge), ("<", Op::Lt), (">", Op::Gt)],
    &[("+", Op::Add), ("-", Op::Sub)],
    &[("*", Op::Mul), ("div", Op::Div), ("mod", Op::Mod)],
];

impl Parser {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn is_symbol(&self, offset: usize, symbol: &str) -> bool {
        matches!(self.tokens.get(self.pos + offset), Some(Token::Symbol(s)) if *s == symbol)
    }

    fn accept(&mut self, symbol: &str) -> bool {
        let found = self.is_symbol(0, symbol);
        self.pos += usize::from(found);
        found
    }

    fn expect(&mut self, symbol: &str) -> Result<(), XPathError> {
        self.accept(symbol).then_some(()).ok_or(XPathError::Syntax)
    }

    fn operator(&mut self, level: usize) -> Option<Op> {
        let text = match self.peek()? {
            Token::Symbol(symbol) => *symbol,
            Token::Name(name) => name.as_str(),
            _ => return None,
        };
        let op = LEVELS[level].iter().find(|(name, _)| *name == text)?.1;
        self.pos += 1;
        Some(op)
    }

    fn binary(&mut self, level: usize) -> Result<Expr, XPathError> {
        if level == LEVELS.len() {
            return self.unary();
        }
        let mut left = self.binary(level + 1)?;
        while let Some(op) = self.operator(level) {
            let right = self.binary(level + 1)?;
            left = Expr::Binary(op, Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn unary(&mut self) -> Result<Expr, XPathError> {
        if self.accept("-") {
            return Ok(Expr::Negate(Box::new(self.unary()?)));
        }
        let mut left = self.path()?;
        while self.accept("|") {
            left = Expr::Binary(Op::Union, Box::new(left), Box::new(self.path()?));
        }
        Ok(left)
    }

    fn path(&mut self) -> Result<Expr, XPathError> {
        if self.accept("//") {
            let mut steps = vec![any_descendant()];
            self.steps(&mut steps)?;
            return Ok(Expr::Path(Start::Root, steps));
        }
        if self.accept("/") {
            let mut steps = Vec::new();
            if self.starts_step() {
                self.steps(&mut steps)?;
            }
            return Ok(Expr::Path(Start::Root, steps));
        }
        if !self.starts_primary() {
            let mut steps = Vec::new();
            self.steps(&mut steps)?;
            return Ok(Expr::Path(Start::Context, steps));
        }
        let mut expression = self.primary()?;
        let predicates = self.predicates()?;
        if !predicates.is_empty() {
            expression = Expr::Filter(Box::new(expression), predicates);
        }
        let mut steps = Vec::new();
        if self.accept("//") {
            steps.push(any_descendant());
        } else if !self.accept("/") {
            return Ok(expression);
        }
        self.steps(&mut steps)?;
        Ok(Expr::Path(Start::Expr(Box::new(expression)), steps))
    }

    fn starts_step(&self) -> bool {
        match self.peek() {
            Some(Token::Name(_)) => true,
            Some(Token::Symbol(symbol)) => matches!(*symbol, "." | ".." | "@" | "*"),
            _ => false,
        }
    }

    /// 基本表达式：变量、括号、字面量、数字或函数调用（节点类型测试除外）。
    fn starts_primary(&self) -> bool {
        match self.peek() {
            Some(
                Token::Variable(_) | Token::Literal(_) | Token::Number(_) | Token::Symbol("("),
            ) => true,
            Some(Token::Name(name)) => {
                self.is_symbol(1, "(")
                    && !matches!(
                        name.as_str(),
                        "node" | "text" | "comment" | "processing-instruction"
                    )
            }
            _ => false,
        }
    }

    fn next(&mut self) -> Result<Token, XPathError> {
        let token = self.peek().cloned().ok_or(XPathError::Syntax)?;
        self.pos += 1;
        Ok(token)
    }

    fn primary(&mut self) -> Result<Expr, XPathError> {
        match self.next()? {
            Token::Variable(name) => Ok(Expr::Variable(name)),
            Token::Literal(text) => Ok(Expr::Literal(text)),
            Token::Number(number) => Ok(Expr::Number(number)),
            Token::Name(name) => {
                self.expect("(")?;
                let mut arguments = Vec::new();
                if !self.accept(")") {
                    loop {
                        arguments.push(self.binary(0)?);
                        if self.accept(")") {
                            break;
                        }
                        self.expect(",")?;
                    }
                }
                Ok(Expr::Call(name, arguments))
            }
            Token::Symbol(_) => {
                let expression = self.binary(0)?;
                self.expect(")")?;
                Ok(expression)
            }
        }
    }

    fn predicates(&mut self) -> Result<Vec<Expr>, XPathError> {
        let mut predicates = Vec::new();
        while self.accept("[") {
            predicates.push(self.binary(0)?);
            self.expect("]")?;
        }
        Ok(predicates)
    }

    fn steps(&mut self, steps: &mut Vec<Step>) -> Result<(), XPathError> {
        loop {
            steps.push(self.step()?);
            if self.accept("//") {
                steps.push(any_descendant());
            } else if !self.accept("/") {
                return Ok(());
            }
        }
    }

    fn step(&mut self) -> Result<Step, XPathError> {
        for (symbol, axis) in [("..", Axis::Parent), (".", Axis::SelfNode)] {
            if self.accept(symbol) {
                return Ok(Step {
                    axis,
                    test: Test::Node,
                    predicates: Vec::new(),
                });
            }
        }
        let axis = if self.accept("@") {
            Axis::Attribute
        } else if self.is_symbol(1, "::") {
            let Token::Name(name) = self.next()? else {
                return Err(XPathError::Syntax);
            };
            self.pos += 1;
            axis(&name)?
        } else {
            Axis::Child
        };
        let test = match self.next()? {
            Token::Symbol("*") => Test::Any,
            Token::Name(name) if self.accept("(") => {
                let test = match name.as_str() {
                    "node" => Test::Node,
                    "text" => Test::Text,
                    "comment" => Test::Comment,
                    "processing-instruction" => Test::ProcessingInstruction,
                    _ => return Err(XPathError::Syntax),
                };
                self.expect(")")?;
                test
            }
            Token::Name(name) => Test::Name(name),
            _ => return Err(XPathError::Syntax),
        };
        Ok(Step {
            axis,
            test,
            predicates: self.predicates()?,
        })
    }
}

fn any_descendant() -> Step {
    Step {
        axis: Axis::DescendantOrSelf,
        test: Test::Node,
        predicates: Vec::new(),
    }
}

fn axis(name: &str) -> Result<Axis, XPathError> {
    Ok(match name {
        "ancestor" => Axis::Ancestor,
        "ancestor-or-self" => Axis::AncestorOrSelf,
        "attribute" => Axis::Attribute,
        "child" => Axis::Child,
        "descendant" => Axis::Descendant,
        "descendant-or-self" => Axis::DescendantOrSelf,
        "following" => Axis::Following,
        "following-sibling" => Axis::FollowingSibling,
        "parent" => Axis::Parent,
        "preceding" => Axis::Preceding,
        "preceding-sibling" => Axis::PrecedingSibling,
        "self" => Axis::SelfNode,
        _ => return Err(XPathError::Syntax),
    })
}
