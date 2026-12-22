//! Python 字面量解析（`ast.literal_eval` 在通知模板里用到的部分）。
//!
//! 通知模板保存为一段 Python 字典字面量，字段值常由多段相邻字符串拼成。这里只接受常量：字符串（含相邻拼接与转义）、
//! 数字、`True`、`False`、`None`、列表、元组与字典；函数调用、变量、运算符等一律报错。集合与字节串不能写入 JSON，
//! Python 在后续序列化时报错，这里直接拒绝。

use serde_json::{Map, Number, Value};

/// 嵌套层数上限。
const MAX_DEPTH: usize = 32;

struct Parser<'a> {
    rest: &'a str,
}

/// 解析一段字面量；错误说明不含模板内容。
///
/// # Errors
///
/// 语法不在支持范围内。
pub fn parse(source: &str) -> Result<Value, String> {
    // `literal_eval` 先去掉开头的空格与制表符；换行等空白由词法分析跳过。
    let mut parser = Parser { rest: source };
    let value = parser.sequence(0)?;
    parser.skip();
    if parser.rest.is_empty() {
        Ok(value)
    } else {
        Err("字面量后有多余内容".into())
    }
}

impl Parser<'_> {
    /// 跳过空白、续行与注释。
    fn skip(&mut self) {
        loop {
            let trimmed = self
                .rest
                .trim_start_matches([' ', '\t', '\n', '\r', '\u{c}']);
            let next = if let Some(comment) = trimmed.strip_prefix('#') {
                &comment[comment.find('\n').unwrap_or(comment.len())..]
            } else {
                trimmed.strip_prefix("\\\n").unwrap_or(trimmed)
            };
            if next.len() == self.rest.len() {
                return;
            }
            self.rest = next;
        }
    }

    fn eat(&mut self, token: char) -> bool {
        self.skip();
        match self.rest.strip_prefix(token) {
            Some(rest) => {
                self.rest = rest;
                true
            }
            None => false,
        }
    }

    /// 顶层表达式：允许不带括号的元组。
    fn sequence(&mut self, depth: usize) -> Result<Value, String> {
        let first = self.value(depth)?;
        if !self.eat(',') {
            return Ok(first);
        }
        let mut items = vec![first];
        loop {
            self.skip();
            if self.rest.is_empty() {
                return Ok(Value::Array(items));
            }
            items.push(self.value(depth)?);
            if !self.eat(',') {
                return Ok(Value::Array(items));
            }
        }
    }

    fn value(&mut self, depth: usize) -> Result<Value, String> {
        if depth > MAX_DEPTH {
            return Err("字面量嵌套过深".into());
        }
        self.skip();
        let first = self.rest.chars().next().ok_or("字面量不完整")?;
        match first {
            '{' => {
                self.rest = &self.rest[1..];
                self.dict(depth)
            }
            '[' => {
                self.rest = &self.rest[1..];
                self.items(']', depth).map(|(items, _)| Value::Array(items))
            }
            '(' => {
                self.rest = &self.rest[1..];
                let (mut items, comma) = self.items(')', depth)?;
                // 括号里只有一个值且没有逗号时不是元组。
                Ok(if items.len() == 1 && !comma {
                    items.remove(0)
                } else {
                    Value::Array(items)
                })
            }
            '+' | '-' | '.' | '0'..='9' => self.number(),
            _ => {
                if let Some(text) = self.strings()? {
                    return Ok(Value::String(text));
                }
                let end = self
                    .rest
                    .find(|c: char| !c.is_alphanumeric() && c != '_')
                    .unwrap_or(self.rest.len());
                let (word, rest) = self.rest.split_at(end);
                let value = match word {
                    "None" => Value::Null,
                    "True" => Value::Bool(true),
                    "False" => Value::Bool(false),
                    _ => return Err("只支持常量".into()),
                };
                self.rest = rest;
                Ok(value)
            }
        }
    }

    /// 逗号分隔的元素，返回是否出现过逗号。
    fn items(&mut self, close: char, depth: usize) -> Result<(Vec<Value>, bool), String> {
        let mut items = Vec::new();
        let mut comma = false;
        loop {
            if self.eat(close) {
                return Ok((items, comma));
            }
            if !items.is_empty() && !comma {
                return Err("元素之间缺少逗号".into());
            }
            items.push(self.value(depth + 1)?);
            let more = self.eat(',');
            comma = more || (comma && items.len() > 1);
            if !more {
                return if self.eat(close) {
                    Ok((items, comma))
                } else {
                    Err("元素之间缺少逗号".into())
                };
            }
        }
    }

    fn dict(&mut self, depth: usize) -> Result<Value, String> {
        let mut map = Map::new();
        loop {
            if self.eat('}') {
                return Ok(Value::Object(map));
            }
            let key = self.value(depth + 1)?;
            if !self.eat(':') {
                return Err("字典缺少冒号".into());
            }
            let value = self.value(depth + 1)?;
            map.insert(json_key(&key)?, value);
            if !self.eat(',') {
                return if self.eat('}') {
                    Ok(Value::Object(map))
                } else {
                    Err("字典元素之间缺少逗号".into())
                };
            }
        }
    }

    fn number(&mut self) -> Result<Value, String> {
        let mut sign = 1;
        while let Some(c @ ('+' | '-')) = self.rest.chars().next() {
            if c == '-' {
                sign = -sign;
            }
            self.rest = self.rest[1..].trim_start_matches([' ', '\t']);
        }
        let bytes = self.rest.as_bytes();
        let end = (0..bytes.len())
            .find(|&index| {
                let exponent_sign = matches!(bytes[index], b'+' | b'-')
                    && index > 0
                    && matches!(bytes[index - 1], b'e' | b'E');
                !(bytes[index].is_ascii_alphanumeric()
                    || matches!(bytes[index], b'.' | b'_')
                    || exponent_sign)
            })
            .unwrap_or(bytes.len());
        let (text, rest) = self.rest.split_at(end);
        let digits = text.replace('_', "");
        let integer = digits
            .parse::<i64>()
            .ok()
            .filter(|n| *n == 0 || !digits.starts_with('0'));
        let value = if let Some(number) = integer {
            Value::from(number * sign)
        } else {
            let float = digits
                .parse::<f64>()
                .ok()
                .filter(|_| digits.contains(['.', 'e', 'E']))
                .and_then(|number| Number::from_f64(if sign < 0 { -number } else { number }));
            Value::Number(float.ok_or("数字无效")?)
        };
        self.rest = rest;
        Ok(value)
    }

    /// 相邻的字符串字面量拼成一个；当前位置不是字符串时返回 `None`。
    fn strings(&mut self) -> Result<Option<String>, String> {
        let mut out: Option<String> = None;
        loop {
            self.skip();
            let prefix_len = self
                .rest
                .find(|c: char| !c.is_ascii_alphabetic())
                .unwrap_or(self.rest.len());
            let (prefix, rest) = self.rest.split_at(prefix_len);
            if !rest.starts_with(['\'', '"']) {
                return Ok(out);
            }
            let raw = match prefix {
                "" | "u" | "U" => false,
                "r" | "R" => true,
                _ => return Err("不支持的字符串前缀".into()),
            };
            self.rest = rest;
            let piece = self.string(raw)?;
            out.get_or_insert_default().push_str(&piece);
        }
    }

    fn string(&mut self, raw: bool) -> Result<String, String> {
        let quote = &self.rest[..1];
        let triple = quote.repeat(3);
        let (delimiter, long) = if self.rest.starts_with(&triple) {
            (triple.as_str(), true)
        } else {
            (quote, false)
        };
        let mut out = String::new();
        let mut rest = &self.rest[delimiter.len()..];
        loop {
            if let Some(after) = rest.strip_prefix(delimiter) {
                self.rest = after;
                return Ok(out);
            }
            let mut chars = rest.chars();
            match chars.next().ok_or("字符串没有结束")? {
                '\n' if !long => return Err("字符串没有结束".into()),
                '\r' => {
                    // 源码中的 `\r\n` 与 `\r` 都视为换行。
                    out.push('\n');
                    rest = chars.as_str();
                    rest = rest.strip_prefix('\n').unwrap_or(rest);
                }
                '\\' if raw => {
                    out.push('\\');
                    if let Some(next) = chars.next() {
                        out.push(next);
                    }
                    rest = chars.as_str();
                }
                '\\' => rest = escape(chars.as_str(), &mut out)?,
                c => {
                    out.push(c);
                    rest = chars.as_str();
                }
            }
        }
    }
}

/// 处理反斜杠后的转义，返回剩余文本；无效的转义按 Python 原样保留反斜杠。
fn escape<'a>(rest: &'a str, out: &mut String) -> Result<&'a str, String> {
    let mut chars = rest.chars();
    let c = chars.next().ok_or("字符串没有结束")?;
    let after = chars.as_str();
    let simple = match c {
        '\n' => return Ok(after),
        '\\' | '\'' | '"' => c,
        'a' => '\u{7}',
        'b' => '\u{8}',
        'f' => '\u{c}',
        'n' => '\n',
        'r' => '\r',
        't' => '\t',
        'v' => '\u{b}',
        '0'..='7' => {
            let len = rest
                .bytes()
                .take(3)
                .take_while(|b| (b'0'..=b'7').contains(b))
                .count();
            let code = u32::from_str_radix(&rest[..len], 8).unwrap_or(0);
            out.push(char::from_u32(code).ok_or("转义字符无效")?);
            return Ok(&rest[len..]);
        }
        'x' | 'u' | 'U' => {
            let len = match c {
                'x' => 2,
                'u' => 4,
                _ => 8,
            };
            let code = after
                .get(..len)
                .filter(|digits| digits.bytes().all(|b| b.is_ascii_hexdigit()))
                .and_then(|digits| u32::from_str_radix(digits, 16).ok())
                .and_then(char::from_u32)
                .ok_or("转义字符无效")?;
            out.push(code);
            return Ok(&after[len..]);
        }
        'N' => return Err("不支持按名称写的字符".into()),
        other => {
            out.push('\\');
            other
        }
    };
    out.push(simple);
    Ok(after)
}

/// `json.dumps` 对字典键的转换。
fn json_key(key: &Value) -> Result<String, String> {
    match key {
        Value::String(text) => Ok(text.clone()),
        Value::Null => Ok("null".into()),
        Value::Bool(_) | Value::Number(_) => Ok(key.to_string()),
        _ => Err("字典的键无效".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn literals() {
        for (source, expected) in [
            ("{'a': 'x' \"y\"\n 'z', }", json!({"a": "xyz"})),
            (
                "  {'a': [1, -2.5, None, True], 'b': (1,), 'c': (2)}  # 注释",
                json!({"a": [1, -2.5, null, true], "b": [1], "c": 2}),
            ),
            (
                "{'a': r'\\n', 'b': '\\n\\x41\\u4e2d\\101\\q\\\n尾'}",
                json!({"a": "\\n", "b": "\nA中A\\q尾"}),
            ),
            (
                "{'a': '''一\n二''', 1: 2, None: 3}",
                json!({"a": "一\n二", "1": 2, "null": 3}),
            ),
            ("()", json!([])),
            ("1, 2", json!([1, 2])),
        ] {
            assert_eq!(parse(source), Ok(expected), "{source}");
        }
        for source in [
            "",
            "{'a'}",
            "{'a': }",
            "{'a': b}",
            "{'a': f'x'}",
            "{'a': 'x'",
            "{'a': 'x' + 'y'}",
            "[1 2]",
            "{'a': 1} x",
            "__import__('os')",
            "{'a': b'x'}",
            "'\\xZZ'",
            "'a\nb'",
            "01",
            "{[1]: 2}",
            "{,}",
        ] {
            assert!(parse(source).is_err(), "{source}");
        }
        assert!(parse(&"[".repeat(100_000)).is_err());
    }
}
