//! 过滤规则布尔表达式解析、token 提取、整串校验与配置诊断。
//!
//! 语法对齐 Python `app/application/rules.py::RuleParser` 与上游
//! `jxxghp/MoviePilot-Rust`（GPL-3.0-or-later）`src/filter/expression.rs`：
//! - 原子：字母开头的字母数字串，或数字开头且包含至少一个字母的字母数字串；
//! - 运算符优先级：`!`（右结合非） > `&`（左结合与） > `|`（左结合或），支持 `(...)`；
//! - 层级串：以 `>` 分隔优先级层级（高优先级在前）。

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::fmt::{Display, Formatter};
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

/// 过滤引擎统一结果类型。
pub type FilterResult<T> = Result<T, FilterError>;

/// 过滤规则解析或求值错误。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FilterError {
    /// 面向日志与接口的中文错误信息。
    message: String,
    /// 若为表达式词法/语法错误，记录出错的字符索引（0-based）。
    position: Option<usize>,
}

impl FilterError {
    /// 创建带中文描述的过滤错误。
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            position: None,
        }
    }

    /// 创建带精确字符位置的语法错误。
    #[must_use]
    pub fn at(position: usize, message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            position: Some(position),
        }
    }

    /// 返回错误消息文本。
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }

    /// 返回词法/语法错误对应的字符位置（若可用）。
    #[must_use]
    pub const fn position(&self) -> Option<usize> {
        self.position
    }
}

impl Display for FilterError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl Error for FilterError {}

/// 单层过滤规则的布尔抽象语法树。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RuleExpr {
    /// 单个规则 ID（如 `4K`、`CNSUB`、`1080P`）。
    Name(String),
    /// 逻辑非（`!expr`）。
    Not(Box<RuleExpr>),
    /// 逻辑与（`left & right`）。
    And(Box<RuleExpr>, Box<RuleExpr>),
    /// 逻辑或（`left | right`）。
    Or(Box<RuleExpr>, Box<RuleExpr>),
}

/// 规整化的抽象语法树表示，用于消除二叉左结合与扁平中缀的结构差异。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CanonicalExpr {
    /// 叶子规则名称。
    Name(String),
    /// 运算符节点：`["not", child]`、`["and", c1, c2, ...]` 或 `["or", c1, c2, ...]`。
    List(Vec<CanonicalExpr>),
}

impl RuleExpr {
    /// 将二叉树规整为与 `contracts/corpus/filter/rule_parse.json` 中 `canonical.production`
    /// 一致的扁平化表达。
    #[must_use]
    pub fn to_canonical(&self) -> CanonicalExpr {
        match self {
            Self::Name(name) => CanonicalExpr::Name(name.clone()),
            Self::Not(inner) => CanonicalExpr::List(vec![
                CanonicalExpr::Name("not".to_string()),
                inner.to_canonical(),
            ]),
            Self::And(_, _) => {
                let mut items = vec![CanonicalExpr::Name("and".to_string())];
                self.collect_and(&mut items);
                CanonicalExpr::List(items)
            }
            Self::Or(_, _) => {
                let mut items = vec![CanonicalExpr::Name("or".to_string())];
                self.collect_or(&mut items);
                CanonicalExpr::List(items)
            }
        }
    }

    fn collect_and(&self, out: &mut Vec<CanonicalExpr>) {
        if let Self::And(left, right) = self {
            left.collect_and(out);
            right.collect_and(out);
        } else {
            out.push(self.to_canonical());
        }
    }

    fn collect_or(&self, out: &mut Vec<CanonicalExpr>) {
        if let Self::Or(left, right) = self {
            left.collect_or(out);
            right.collect_or(out);
        } else {
            out.push(self.to_canonical());
        }
    }
}

/// 带起始字符偏移的词法单元。
#[derive(Clone, Debug, Eq, PartialEq)]
struct PositionedToken {
    kind: TokenKind,
    pos: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum TokenKind {
    Name(String),
    Not,
    And,
    Or,
    LParen,
    RParen,
}

/// 解析单层过滤规则表达式并返回布尔 AST。
pub fn parse_filter_rule(expression: &str) -> FilterResult<RuleExpr> {
    let char_len = expression.chars().count();
    let tokens = tokenize_rule(expression)?;
    let mut parser = RuleParserState {
        tokens,
        index: 0,
        end_pos: char_len,
    };
    let expr = parser.parse_expression()?;
    if let Some(remaining) = parser.current() {
        return Err(FilterError::at(
            remaining.pos,
            "规则表达式包含无法解析的剩余内容",
        ));
    }
    Ok(expr)
}

/// 将规则字符串切分为名称、逻辑符和括号，并记录每个词元的字符偏移。
fn tokenize_rule(expression: &str) -> FilterResult<Vec<PositionedToken>> {
    let chars: Vec<char> = expression.chars().collect();
    let mut tokens = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        if ch.is_whitespace() {
            index += 1;
            continue;
        }
        let pos = index;
        match ch {
            '!' => {
                tokens.push(PositionedToken {
                    kind: TokenKind::Not,
                    pos,
                });
                index += 1;
            }
            '&' => {
                tokens.push(PositionedToken {
                    kind: TokenKind::And,
                    pos,
                });
                index += 1;
            }
            '|' => {
                tokens.push(PositionedToken {
                    kind: TokenKind::Or,
                    pos,
                });
                index += 1;
            }
            '(' => {
                tokens.push(PositionedToken {
                    kind: TokenKind::LParen,
                    pos,
                });
                index += 1;
            }
            ')' => {
                tokens.push(PositionedToken {
                    kind: TokenKind::RParen,
                    pos,
                });
                index += 1;
            }
            _ => {
                let start = index;
                while index < chars.len() && chars[index].is_ascii_alphanumeric() {
                    index += 1;
                }
                if start == index {
                    return Err(FilterError::at(pos, format!("非法规则字符: {ch}")));
                }
                let name: String = chars[start..index].iter().collect();
                if !is_valid_rule_name(&name) {
                    return Err(FilterError::at(pos, format!("非法规则名称: {name}")));
                }
                tokens.push(PositionedToken {
                    kind: TokenKind::Name(name),
                    pos,
                });
            }
        }
    }
    if tokens.is_empty() {
        return Err(FilterError::at(0, "规则表达式不能为空"));
    }
    Ok(tokens)
}

/// 判断规则 ID 是否符合 `RuleParser` 语法：仅由 ASCII 字母数字组成，且包含至少一个字母。
#[must_use]
pub fn is_valid_rule_name(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if first.is_ascii_alphabetic() {
        return chars.all(|ch| ch.is_ascii_alphanumeric());
    }
    if first.is_ascii_digit() {
        let mut seen_alpha = false;
        for ch in name.chars().skip_while(char::is_ascii_digit) {
            if !ch.is_ascii_alphanumeric() {
                return false;
            }
            if ch.is_ascii_alphabetic() {
                seen_alpha = true;
            }
        }
        return seen_alpha;
    }
    false
}

struct RuleParserState {
    tokens: Vec<PositionedToken>,
    index: usize,
    end_pos: usize,
}

impl RuleParserState {
    fn current(&self) -> Option<&PositionedToken> {
        self.tokens.get(self.index)
    }

    fn current_pos(&self) -> usize {
        self.current().map_or(self.end_pos, |token| token.pos)
    }

    fn parse_expression(&mut self) -> FilterResult<RuleExpr> {
        self.parse_or()
    }

    fn parse_or(&mut self) -> FilterResult<RuleExpr> {
        let mut expr = self.parse_and()?;
        while self.consume(&TokenKind::Or) {
            let right = self.parse_and()?;
            expr = RuleExpr::Or(Box::new(expr), Box::new(right));
        }
        Ok(expr)
    }

    fn parse_and(&mut self) -> FilterResult<RuleExpr> {
        let mut expr = self.parse_not()?;
        while self.consume(&TokenKind::And) {
            let right = self.parse_not()?;
            expr = RuleExpr::And(Box::new(expr), Box::new(right));
        }
        Ok(expr)
    }

    fn parse_not(&mut self) -> FilterResult<RuleExpr> {
        if self.consume(&TokenKind::Not) {
            return Ok(RuleExpr::Not(Box::new(self.parse_not()?)));
        }
        self.parse_primary()
    }

    fn parse_primary(&mut self) -> FilterResult<RuleExpr> {
        let Some(token) = self.current().cloned() else {
            return Err(FilterError::at(self.end_pos, "规则表达式意外结束"));
        };
        match token.kind {
            TokenKind::Name(name) => {
                self.index += 1;
                Ok(RuleExpr::Name(name))
            }
            TokenKind::LParen => {
                self.index += 1;
                let expr = self.parse_expression()?;
                if !self.consume(&TokenKind::RParen) {
                    return Err(FilterError::at(self.current_pos(), "规则表达式缺少右括号"));
                }
                Ok(expr)
            }
            _ => Err(FilterError::at(token.pos, "规则表达式缺少规则名称")),
        }
    }

    fn consume(&mut self, expected: &TokenKind) -> bool {
        if self.current().is_some_and(|token| &token.kind == expected) {
            self.index += 1;
            true
        } else {
            false
        }
    }
}

/// 提取规则串中的候选规则 ID（对应 Python `RULE_TOKEN_PATTERN`: `[A-Za-z][A-Za-z0-9]*|[0-9][A-Za-z0-9]+`），
/// 按首次出现顺序去重。
#[must_use]
pub fn extract_rule_tokens(rule_string: &str) -> Vec<String> {
    let chars: Vec<char> = rule_string.chars().collect();
    let mut tokens = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        if ch.is_ascii_alphanumeric() {
            let start = index;
            while index < chars.len() && chars[index].is_ascii_alphanumeric() {
                index += 1;
            }
            let token: String = chars[start..index].iter().collect();
            // 数字开头时至少两个字符；单个数字不是规则 ID。
            let valid = ch.is_ascii_alphabetic() || token.len() >= 2;
            if valid && !tokens.contains(&token) {
                tokens.push(token);
            }
        } else {
            index += 1;
        }
    }
    tokens
}

/// 多层规则串中单个优先级层级的解析摘要。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ParsedRuleLevel {
    /// 优先级序号（从 1 开始，越小越优先）。
    pub priority: usize,
    /// 该层去除首尾空白后的原始表达式。
    pub expression: String,
    /// 该层引用的规则 ID 列表（按首次出现顺序去重）。
    pub referenced_rules: Vec<String>,
}

/// 完整规则串的拆层与校验结果（供 `/rule/groups` 等接口复用）。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ParsedRuleString {
    /// 以 `" > "` 规整拼接后的规则串。
    pub rule_string: String,
    /// 各优先级层级摘要。
    pub levels: Vec<ParsedRuleLevel>,
    /// 全串引用的规则 ID 列表（按首次出现顺序去重）。
    pub referenced_rules: Vec<String>,
}

/// 按 `>` 拆层并逐层校验整条规则串语法（对应 Python `parse_rule_string`）。
pub fn parse_rule_string(rule_string: &str) -> Result<ParsedRuleString, String> {
    let normalized = rule_string.trim();
    if normalized.is_empty() {
        return Err("rule_string 不能为空".to_owned());
    }
    let levels: Vec<&str> = normalized.split('>').map(str::trim).collect();
    if levels.iter().any(|level| level.is_empty()) {
        return Err("rule_string 不能包含空层级，请检查 '>' 两侧内容".to_owned());
    }
    let mut parsed_levels = Vec::with_capacity(levels.len());
    for (index, level) in levels.iter().enumerate() {
        if let Err(error) = parse_filter_rule(level) {
            let position = error.position().unwrap_or(0);
            return Err(format!(
                "规则串第 {} 层语法错误: 无法解析位置 {position} 处的内容",
                index + 1
            ));
        }
        parsed_levels.push(ParsedRuleLevel {
            priority: index + 1,
            expression: (*level).to_owned(),
            referenced_rules: extract_rule_tokens(level),
        });
    }
    Ok(ParsedRuleString {
        rule_string: levels.join(" > "),
        levels: parsed_levels,
        referenced_rules: extract_rule_tokens(normalized),
    })
}

/// 规则串配置错误分类代码（对齐 Python `RuleStringValidationError.code`）。
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleValidationCode {
    /// 引用了不合法的规则 ID（含空格、非法字符或纯数字等）。
    RuleIdInvalid,
    /// 引用了当前规则集中不存在的规则 ID。
    RuleIdMissing,
    /// 运算符、括号或优先级层级语法错误。
    RuleSyntaxInvalid,
}

impl RuleValidationCode {
    /// 返回与 Python 一致的蛇形字符串代码。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RuleIdInvalid => "rule_id_invalid",
            Self::RuleIdMissing => "rule_id_missing",
            Self::RuleSyntaxInvalid => "rule_syntax_invalid",
        }
    }
}

/// 规则串配置诊断错误（对齐 Python `app/application/rules.py::RuleStringValidationError`）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuleStringValidationError {
    /// 稳定错误分类代码。
    pub code: RuleValidationCode,
    /// 相关完整规则 ID 列表（按首次出现去重，语法错误时为空）。
    pub rule_ids: Vec<String>,
    /// 中文错误说明。
    pub message: String,
}

impl Display for RuleStringValidationError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl Error for RuleStringValidationError {}

static OPERAND_SPAN_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^!&|()>]+").unwrap());

/// 按完整操作数诊断规则表达式配置错误（对应 Python `describe_rule_string_error`）。
///
/// 本函数仅用于配置诊断与错误定位；过滤引擎运行期仍遵循按需延迟解析层级的语义。
#[must_use]
pub fn describe_rule_string_error<S: std::hash::BuildHasher>(
    rule_string: &str,
    available_rule_ids: &HashSet<String, S>,
) -> Option<RuleStringValidationError> {
    let mut sorted_available: Vec<&String> = available_rule_ids.iter().collect();
    sorted_available.sort();
    let mut aliases: HashMap<&str, Vec<&str>> = HashMap::new();
    for rule_id in sorted_available {
        aliases
            .entry(rule_id.trim())
            .or_default()
            .push(rule_id.as_str());
    }

    let mut invalid_ids = Vec::new();
    let mut missing_ids = Vec::new();
    for mat in OPERAND_SPAN_RE.find_iter(rule_string) {
        let operand = mat.as_str().trim();
        if operand.is_empty() {
            continue;
        }
        let originals: Vec<&str> = if available_rule_ids.contains(operand) {
            vec![operand]
        } else if let Some(list) = aliases.get(operand) {
            list.clone()
        } else {
            vec![operand]
        };
        let invalid: Vec<&str> = originals
            .into_iter()
            .filter(|rule_id| !is_valid_rule_name(rule_id))
            .collect();
        if !invalid.is_empty() {
            for item in invalid {
                if !invalid_ids.iter().any(|existing| existing == item) {
                    invalid_ids.push(item.to_string());
                }
            }
        } else if !available_rule_ids.contains(operand)
            && !missing_ids.iter().any(|existing| existing == operand)
        {
            missing_ids.push(operand.to_string());
        }
    }

    if !invalid_ids.is_empty() {
        let labels = format_rule_id_labels(&invalid_ids);
        return Some(RuleStringValidationError {
            code: RuleValidationCode::RuleIdInvalid,
            rule_ids: invalid_ids,
            message: format!(
                "引用了无效的规则 ID：{labels}；ID 仅支持英文字母和数字，且至少包含一个字母"
            ),
        });
    }
    if !missing_ids.is_empty() {
        let labels = format_rule_id_labels(&missing_ids);
        return Some(RuleStringValidationError {
            code: RuleValidationCode::RuleIdMissing,
            rule_ids: missing_ids,
            message: format!("引用了不存在的规则 ID：{labels}"),
        });
    }

    for level in rule_string.split('>') {
        let trimmed = level.trim();
        if trimmed.is_empty() || parse_filter_rule(trimmed).is_err() {
            return Some(RuleStringValidationError {
                code: RuleValidationCode::RuleSyntaxInvalid,
                rule_ids: Vec::new(),
                message: "规则表达式语法错误，请检查运算符、括号和优先级层级".to_string(),
            });
        }
    }
    None
}

fn format_rule_id_labels(rule_ids: &[String]) -> String {
    rule_ids
        .iter()
        .map(|id| format!("'{}'", id.replace('\\', "\\\\").replace('\'', "\\'")))
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::{
        RuleExpr, RuleValidationCode, describe_rule_string_error, extract_rule_tokens,
        parse_filter_rule, parse_rule_string,
    };

    #[test]
    fn parses_boolean_precedence_and_parentheses() {
        let parsed = parse_filter_rule("HDR & (4K | 1080P) & !BLU").expect("valid expression");
        assert!(matches!(parsed, RuleExpr::And(_, _)));
        assert_eq!(
            parse_filter_rule("((4K))").expect("redundant parens"),
            RuleExpr::Name("4K".to_string())
        );
    }

    #[test]
    fn rejects_invalid_expressions() {
        assert!(parse_filter_rule("").is_err());
        assert!(parse_filter_rule("HDR & (").is_err());
        assert!(parse_filter_rule("HDR + 4K").is_err());
        assert!(parse_filter_rule("123").is_err());
        assert!(parse_filter_rule("A B").is_err());
    }

    #[test]
    fn parse_rule_string_and_tokens_match_api_contract() {
        let parsed = parse_rule_string(" CNSUB & 4K > !BLU | (HDR & 1080P) ").unwrap();
        assert_eq!(parsed.rule_string, "CNSUB & 4K > !BLU | (HDR & 1080P)");
        assert_eq!(
            parsed.referenced_rules,
            vec!["CNSUB", "4K", "BLU", "HDR", "1080P"]
        );
        assert!(parse_rule_string("A > ").is_err());
        assert_eq!(extract_rule_tokens("1 & 12 & A1"), vec!["12", "A1"]);
    }

    #[test]
    fn diagnoses_invalid_missing_and_syntax_errors() {
        let available: HashSet<String> = ["4K", "HDR", "BAD ID"]
            .into_iter()
            .map(str::to_string)
            .collect();
        let invalid = describe_rule_string_error("BAD ID & 4K", &available).unwrap();
        assert_eq!(invalid.code, RuleValidationCode::RuleIdInvalid);
        assert_eq!(invalid.rule_ids, vec!["BAD ID"]);

        let missing = describe_rule_string_error("NOSUCH & 4K", &available).unwrap();
        assert_eq!(missing.code, RuleValidationCode::RuleIdMissing);
        assert_eq!(missing.rule_ids, vec!["NOSUCH"]);

        let syntax = describe_rule_string_error("( > 4K", &available).unwrap();
        assert_eq!(syntax.code, RuleValidationCode::RuleSyntaxInvalid);
    }
}
