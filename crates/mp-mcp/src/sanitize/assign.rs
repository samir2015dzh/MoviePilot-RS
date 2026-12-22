//! 文本里的赋值写法（`token=…`、`"password": "…"`、URL 查询参数等），Python `_sanitize_assignments`。
//!
//! 单向扫描字段头，凭据字段的值按引号、括号与分隔符确定边界；未闭合的结构按凭据处理到末尾。

use mp_config::is_py_space;

use super::key::{is_secret_key, normalize};
use super::{IDENTITY_VALUE_FIELDS, REDACTED};

fn key_start(char: char) -> bool {
    char == '_' || char.is_ascii_alphanumeric()
}

fn key_char(char: char, quoted: bool) -> bool {
    key_start(char) || matches!(char, '.' | '-') || (quoted && matches!(char, ' ' | '\t'))
}

fn closer(char: char) -> Option<char> {
    match char {
        '[' => Some(']'),
        '{' => Some('}'),
        '(' => Some(')'),
        _ => None,
    }
}

/// 引号包装：引号、前面的反斜杠数量与已扫描位置。
struct Wrapper {
    quote: Option<char>,
    slashes: usize,
    next: usize,
}

struct Header {
    start: usize,
    key: String,
    value: usize,
}

struct Scanner<'a>(&'a [char]);

impl Scanner<'_> {
    fn at(&self, index: usize) -> Option<char> {
        self.0.get(index).copied()
    }

    fn skip(&self, mut index: usize, matches: impl Fn(char) -> bool) -> usize {
        while self.at(index).is_some_and(&matches) {
            index += 1;
        }
        index
    }

    fn wrapper(&self, start: usize) -> Wrapper {
        let at = self.skip(start, |char| char == '\\');
        let quote = self.at(at).filter(|char| matches!(char, '"' | '\''));
        Wrapper {
            quote,
            slashes: at - start,
            next: at + usize::from(quote.is_some()),
        }
    }

    /// 跟踪片段里尚未闭合的引号。
    fn quote_context(
        &self,
        mut cursor: usize,
        end: usize,
        mut active: Option<char>,
    ) -> Option<char> {
        while cursor < end {
            let Some(char) = self.at(cursor) else { break };
            if char == '\\' {
                cursor += 2;
                continue;
            }
            if active == Some(char) {
                active = None;
            } else if active.is_none() && matches!(char, '"' | '\'') {
                active = Some(char);
            }
            cursor += 1;
        }
        active
    }

    /// 同层引号的结束位置，更深一层的转义引号算作内容。
    fn quoted_end(&self, mut cursor: usize, quote: char, slashes: usize) -> usize {
        while let Some(char) = self.at(cursor) {
            if char == '\\' {
                let start = cursor;
                cursor = self.skip(cursor, |char| char == '\\');
                let count = cursor - start;
                if self.at(cursor) == Some(quote)
                    && count >= slashes
                    && (count - slashes).is_multiple_of(2 * (slashes + 1))
                {
                    return cursor + 1;
                }
                if cursor < self.0.len() {
                    cursor += 1;
                }
                continue;
            }
            if slashes == 0 && char == quote {
                return cursor + 1;
            }
            cursor += 1;
        }
        self.0.len()
    }

    /// 没有引号的值的结束位置，只在括号外识别分隔符。
    fn bare_end(&self, start: usize, delimiters: &str, outer: Option<char>) -> usize {
        let mut stack: Vec<char> = Vec::new();
        let mut cursor = start;
        while let Some(char) = self.at(cursor) {
            if stack.is_empty() && outer == Some(char) {
                return cursor;
            }
            if char == '\\' {
                let end = self.skip(cursor, |char| char == '\\');
                let Some(next) = self.at(end) else {
                    return self.0.len();
                };
                let slashes = end - cursor;
                if matches!(next, '"' | '\'') {
                    cursor = self.quoted_end(end + 1, next, slashes);
                } else if let Some(close) = closer(next) {
                    stack.push(close);
                    cursor = end + 1;
                } else {
                    cursor = end + slashes % 2;
                }
                continue;
            }
            if matches!(char, '"' | '\'') {
                cursor = self.quoted_end(cursor + 1, char, 0);
                continue;
            }
            if let Some(close) = closer(char) {
                stack.push(close);
            } else if matches!(char, ']' | '}' | ')') {
                match stack.last() {
                    None if delimiters.contains(char) => return cursor,
                    Some(expected) if *expected == char => {
                        stack.pop();
                    }
                    _ => return self.0.len(),
                }
            } else if stack.is_empty() && delimiters.contains(char) {
                return cursor;
            }
            cursor += 1;
        }
        self.0.len()
    }

    fn header(&self, mut cursor: usize) -> Option<Header> {
        while cursor < self.0.len() {
            let start = cursor;
            if start > 0 && self.0[start - 1].is_ascii_alphanumeric() {
                cursor += 1;
                continue;
            }
            let wrapper = self.wrapper(cursor);
            let key_from = if wrapper.quote.is_some() {
                self.skip(wrapper.next, |char| matches!(char, ' ' | '\t'))
            } else if wrapper.slashes > 0 {
                cursor = wrapper.next;
                continue;
            } else {
                cursor
            };
            if !self.at(key_from).is_some_and(key_start) {
                cursor += 1;
                continue;
            }
            let quoted = wrapper.quote.is_some();
            let key_end = self.skip(key_from + 1, |char| key_char(char, quoted));
            let mut end = key_end;
            if quoted {
                let closing = self.skip(end, |char| char == '\\');
                if self.at(closing) != wrapper.quote || closing - end != wrapper.slashes {
                    // 引号不是字段名的一部分时，从引号里的第一个字符重试一次。
                    cursor = key_from;
                    continue;
                }
                end = closing + 1;
            }
            end = self.skip(end, is_py_space);
            if !matches!(self.at(end), Some(':' | '=')) {
                cursor = key_end;
                continue;
            }
            return Some(Header {
                start,
                key: self.0[key_from..key_end].iter().collect(),
                value: self.skip(end + 1, is_py_space),
            });
        }
        None
    }

    fn value_end(&self, header: &Header, active: Option<char>) -> usize {
        if header.value >= self.0.len() {
            return header.value;
        }
        let wrapper = self.wrapper(header.value);
        if let Some(quote) = wrapper.quote {
            if wrapper.slashes == 0 && active == Some(quote) {
                return header.value;
            }
            return self.quoted_end(wrapper.next, quote, wrapper.slashes);
        }
        let in_url = header.start > 0 && matches!(self.0[header.start - 1], '?' | '&' | '#');
        let delimiters = if in_url { ",;}\r\n&#" } else { ",;}\r\n" };
        self.bare_end(header.value, delimiters, active)
    }
}

/// 遮住凭据字段的值；`identity_values` 时连同身份不明的通用“值”字段一起遮住（被截断的 JSON）。
pub(super) fn sanitize(text: &str, identity_values: bool) -> String {
    let value: Vec<char> = text.chars().collect();
    let scanner = Scanner(&value);
    let mut out = String::new();
    let mut emitted = 0;
    let mut from = 0;
    let mut context = 0;
    let mut active = None;
    while let Some(header) = scanner.header(from) {
        active = scanner.quote_context(context, header.start, active);
        let secret = is_secret_key(&header.key)
            || (identity_values
                && IDENTITY_VALUE_FIELDS.contains(&normalize(&header.key).as_str()));
        if secret {
            out.extend(&value[emitted..header.value]);
            out.push_str(REDACTED);
            emitted = scanner.value_end(&header, active);
            from = emitted;
        } else {
            // 只越过字段头，值里面的网址参数或嵌套内容仍会继续扫描。
            from = header.value;
        }
        active = scanner.quote_context(header.start, from, active);
        context = from;
    }
    out.extend(&value[emitted..]);
    out
}
