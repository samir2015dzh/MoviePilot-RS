//! 按 Python `json.loads(bytes)`（C 加速扫描器）的规则解码响应正文，错误消息逐字一致。
//!
//! 豆瓣客户端把 `resp.json()` 的异常原样抛给调用方（`match_doubaninfo` 还会据此重试），
//! 异常消息因此是契约的一部分：`Expecting value: line 1 column 1 (char 0)` 这类位置按解码后的
//! 字符（不是字节）计算。
//!
//! 规则：
//! - 正文以 UTF-8 BOM 开头时去掉 BOM（Python 用 `utf-8-sig` 解码）；
//! - 不是合法 UTF-8 时报 `UnicodeDecodeError`，消息格式同 `CPython` 的 UTF-8 解码器；
//! - 语法错误按 `CPython` `_json.c` 的检查顺序与位置报告 `JSONDecodeError`；
//! - 解析成功的值按 Python 语义构造：重复键保留首次位置、取最后的值；`\uXXXX` 代理对合并。
//!
//! 与 Python 的差异（`serde_json::Value` 无法表示的值）：`NaN`、`Infinity`、`-Infinity` 解析为
//! `null`；孤立的代理码元替换为 U+FFFD；超出 64 位的整数按浮点保存。正文前 4 个字节含 NUL 时
//! Python 会按 UTF-16/32 解码，这里仍按 UTF-8 处理。

use serde_json::{Map, Number, Value};

use super::error::DoubanError;

/// 解码响应正文。
///
/// # Errors
///
/// 正文不是合法 UTF-8 时返回 [`DoubanError::InvalidEncoding`]，不是合法 JSON 时返回
/// [`DoubanError::InvalidJson`]。
pub fn loads(bytes: &[u8]) -> Result<Value, DoubanError> {
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    let text = std::str::from_utf8(bytes).map_err(|err| decode_error(bytes, &err))?;
    let chars: Vec<char> = text.chars().collect();
    let mut scanner = Scanner { s: &chars };
    let start = scanner.skip_ws(0);
    let (value, end) = scanner.scan_once(start).map_err(|err| scanner.error(err))?;
    let end = scanner.skip_ws(end);
    if end != chars.len() {
        return Err(scanner.error(Fail::Error("Extra data", end)));
    }
    Ok(value)
}

/// `CPython` UTF-8 解码器的错误消息。
fn decode_error(bytes: &[u8], err: &std::str::Utf8Error) -> DoubanError {
    let start = err.valid_up_to();
    let first = bytes[start];
    let (len, reason) = match err.error_len() {
        None => (bytes.len() - start, "unexpected end of data"),
        Some(len) => {
            let invalid_start = matches!(first, 0x80..=0xc1 | 0xf5..=0xff);
            (
                len,
                if invalid_start {
                    "invalid start byte"
                } else {
                    "invalid continuation byte"
                },
            )
        }
    };
    let message = if len <= 1 {
        format!("'utf-8' codec can't decode byte 0x{first:02x} in position {start}: {reason}")
    } else {
        format!(
            "'utf-8' codec can't decode bytes in position {start}-{}: {reason}",
            start + len - 1
        )
    };
    DoubanError::InvalidEncoding(message)
}

/// 扫描失败：`StopIteration(idx)`（由上层转成 `Expecting value`）或带位置的错误。
#[derive(Clone, Copy)]
enum Fail {
    Stop(usize),
    Error(&'static str, usize),
}

struct Scanner<'a> {
    s: &'a [char],
}

fn is_ws(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r')
}

impl Scanner<'_> {
    fn at(&self, index: usize) -> Option<char> {
        self.s.get(index).copied()
    }

    fn skip_ws(&self, mut index: usize) -> usize {
        while self.at(index).is_some_and(is_ws) {
            index += 1;
        }
        index
    }

    fn error(&self, fail: Fail) -> DoubanError {
        let (message, pos) = match fail {
            Fail::Stop(pos) => ("Expecting value", pos),
            Fail::Error(message, pos) => (message, pos),
        };
        let before = &self.s[..pos.min(self.s.len())];
        let lineno = before.iter().filter(|c| **c == '\n').count() + 1;
        let colno = match before.iter().rposition(|c| *c == '\n') {
            Some(newline) => pos - newline,
            None => pos + 1,
        };
        DoubanError::InvalidJson(format!(
            "{message}: line {lineno} column {colno} (char {pos})"
        ))
    }

    fn starts_with(&self, index: usize, word: &str) -> bool {
        (index..)
            .zip(word.chars())
            .all(|(position, expected)| self.at(position) == Some(expected))
    }

    fn scan_once(&mut self, index: usize) -> Result<(Value, usize), Fail> {
        let Some(c) = self.at(index) else {
            return Err(Fail::Stop(index));
        };
        match c {
            '"' => {
                let (text, end) = self.scan_string(index + 1)?;
                Ok((Value::String(text), end))
            }
            '{' => self.parse_object(index + 1),
            '[' => self.parse_array(index + 1),
            'n' if self.starts_with(index, "null") => Ok((Value::Null, index + 4)),
            't' if self.starts_with(index, "true") => Ok((Value::Bool(true), index + 4)),
            'f' if self.starts_with(index, "false") => Ok((Value::Bool(false), index + 5)),
            'N' if self.starts_with(index, "NaN") => Ok((Value::Null, index + 3)),
            'I' if self.starts_with(index, "Infinity") => Ok((Value::Null, index + 8)),
            '-' if self.starts_with(index, "-Infinity") => Ok((Value::Null, index + 9)),
            _ => self.match_number(index),
        }
    }

    fn match_number(&self, start: usize) -> Result<(Value, usize), Fail> {
        let digit = |index: usize| self.at(index).is_some_and(|c| c.is_ascii_digit());
        let mut index = start;
        if self.at(index) == Some('-') {
            index += 1;
        }
        match self.at(index) {
            Some('1'..='9') => {
                index += 1;
                while digit(index) {
                    index += 1;
                }
            }
            Some('0') => index += 1,
            _ => return Err(Fail::Stop(start)),
        }
        let mut is_float = false;
        if self.at(index) == Some('.') && digit(index + 1) {
            is_float = true;
            index += 2;
            while digit(index) {
                index += 1;
            }
        }
        if matches!(self.at(index), Some('e' | 'E')) {
            let e_start = index;
            index += 1;
            if matches!(self.at(index), Some('+' | '-')) {
                index += 1;
            }
            if digit(index) {
                is_float = true;
                while digit(index) {
                    index += 1;
                }
            } else {
                index = e_start;
            }
        }
        let literal: String = self.s[start..index].iter().collect();
        let value = if is_float {
            literal
                .parse::<f64>()
                .ok()
                .and_then(Number::from_f64)
                .map_or(Value::Null, Value::Number)
        } else if let Ok(int) = literal.parse::<i64>() {
            Value::from(int)
        } else if let Ok(int) = literal.parse::<u64>() {
            Value::from(int)
        } else {
            literal
                .parse::<f64>()
                .ok()
                .and_then(Number::from_f64)
                .map_or(Value::Null, Value::Number)
        };
        Ok((value, index))
    }

    /// `scanstring`：`end` 指向开引号之后。
    fn scan_string(&self, end: usize) -> Result<(String, usize), Fail> {
        let begin = end - 1;
        let len = self.s.len();
        let mut out = String::new();
        let mut index = end;
        loop {
            let Some(c) = self.at(index) else {
                return Err(Fail::Error("Unterminated string starting at", begin));
            };
            match c {
                '"' => return Ok((out, index + 1)),
                '\\' => {
                    let Some(esc) = self.at(index + 1) else {
                        return Err(Fail::Error("Unterminated string starting at", begin));
                    };
                    if esc == 'u' {
                        let (unit, next) = self.hex4(index + 2)?;
                        let mut code = unit;
                        let mut after = next;
                        if (0xd800..=0xdbff).contains(&unit)
                            && after + 6 < len
                            && self.at(after) == Some('\\')
                            && self.at(after + 1) == Some('u')
                        {
                            let (low, low_end) = self.hex4(after + 2)?;
                            if (0xdc00..=0xdfff).contains(&low) {
                                code = 0x10000 + (((unit - 0xd800) << 10) | (low - 0xdc00));
                                after = low_end;
                            }
                        }
                        out.push(char::from_u32(code).unwrap_or('\u{fffd}'));
                        index = after;
                    } else {
                        let decoded = match esc {
                            '"' => '"',
                            '\\' => '\\',
                            '/' => '/',
                            'b' => '\u{8}',
                            'f' => '\u{c}',
                            'n' => '\n',
                            'r' => '\r',
                            't' => '\t',
                            _ => return Err(Fail::Error("Invalid \\escape", index)),
                        };
                        out.push(decoded);
                        index += 2;
                    }
                }
                c if u32::from(c) < 0x20 => {
                    return Err(Fail::Error("Invalid control character at", index));
                }
                c => {
                    out.push(c);
                    index += 1;
                }
            }
        }
    }

    /// 读取 `\u` 之后的 4 位十六进制；`start` 指向第一位。不足或非法时报告在 `u` 的位置。
    fn hex4(&self, start: usize) -> Result<(u32, usize), Fail> {
        let error = Fail::Error("Invalid \\uXXXX escape", start - 1);
        // C 实现要求 4 位十六进制之后至少还有一个字符（`end >= len` 即报错）
        if start + 4 >= self.s.len() {
            return Err(error);
        }
        let mut value = 0u32;
        for offset in 0..4 {
            let Some(digit) = self.s[start + offset].to_digit(16) else {
                return Err(error);
            };
            value = value * 16 + digit;
        }
        Ok((value, start + 4))
    }

    /// `parse_object`：`end` 指向 `{` 之后。
    fn parse_object(&mut self, end: usize) -> Result<(Value, usize), Fail> {
        let mut map = Map::new();
        let mut end = self.skip_ws(end);
        match self.at(end) {
            Some('}') => return Ok((Value::Object(map), end + 1)),
            Some('"') => {}
            _ => {
                return Err(Fail::Error(
                    "Expecting property name enclosed in double quotes",
                    end,
                ));
            }
        }
        end += 1;
        loop {
            let (key, after_key) = self.scan_string(end)?;
            end = self.skip_ws(after_key);
            if self.at(end) != Some(':') {
                return Err(Fail::Error("Expecting ':' delimiter", end));
            }
            end = self.skip_ws(end + 1);
            let (value, after_value) = self.scan_once(end).map_err(|fail| match fail {
                Fail::Stop(pos) => Fail::Error("Expecting value", pos),
                other @ Fail::Error(..) => other,
            })?;
            map.insert(key, value);
            end = self.skip_ws(after_value);
            let next = self.at(end);
            end += 1;
            match next {
                Some('}') => return Ok((Value::Object(map), end)),
                Some(',') => {}
                _ => return Err(Fail::Error("Expecting ',' delimiter", end - 1)),
            }
            let comma = end - 1;
            end = self.skip_ws(end);
            let next = self.at(end);
            end += 1;
            match next {
                Some('"') => {}
                Some('}') => {
                    return Err(Fail::Error(
                        "Illegal trailing comma before end of object",
                        comma,
                    ));
                }
                _ => {
                    return Err(Fail::Error(
                        "Expecting property name enclosed in double quotes",
                        end - 1,
                    ));
                }
            }
        }
    }

    /// `parse_array`：`end` 指向 `[` 之后。
    fn parse_array(&mut self, end: usize) -> Result<(Value, usize), Fail> {
        let mut items = Vec::new();
        let mut end = self.skip_ws(end);
        if self.at(end) == Some(']') {
            return Ok((Value::Array(items), end + 1));
        }
        loop {
            let (value, after) = self.scan_once(end).map_err(|fail| match fail {
                Fail::Stop(pos) => Fail::Error("Expecting value", pos),
                other @ Fail::Error(..) => other,
            })?;
            items.push(value);
            end = self.skip_ws(after);
            let next = self.at(end);
            end += 1;
            match next {
                Some(']') => return Ok((Value::Array(items), end)),
                Some(',') => {}
                _ => return Err(Fail::Error("Expecting ',' delimiter", end - 1)),
            }
            let comma = end - 1;
            end = self.skip_ws(end);
            if self.at(end) == Some(']') {
                return Err(Fail::Error(
                    "Illegal trailing comma before end of array",
                    comma,
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positions_count_characters() {
        let err = loads("\n中文\n".as_bytes()).unwrap_err();
        assert_eq!(err.to_string(), "Expecting value: line 2 column 1 (char 1)");
        assert_eq!(
            loads(b"{\"k\":1,\"k\":2,\"j\":3}").unwrap().to_string(),
            r#"{"k":2,"j":3}"#
        );
    }
}
