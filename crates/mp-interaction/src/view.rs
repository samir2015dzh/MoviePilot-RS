//! 分页、按钮与表格（Python `app/application/messaging/interaction/__init__.py`）。

use serde_json::{Value, json};

/// 一个按钮。
pub(crate) fn button(text: impl Into<String>, data: impl Into<String>) -> Value {
    json!({"text": text.into(), "callback_data": data.into()})
}

/// 列表的一页：起止位置、规范后的页码与总页数。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Page {
    /// 当前页，从 0 开始。
    pub index: usize,
    /// 总页数，至少为 1。
    pub total: usize,
    size: usize,
}

impl Page {
    /// 按总条数规范页码。
    pub fn new(count: usize, index: usize, size: usize) -> Self {
        let total = count.div_ceil(size).max(1);
        Self {
            index: index.min(total - 1),
            total,
            size,
        }
    }

    /// 本页的内容。
    pub fn slice<T>(self, items: &[T]) -> &[T] {
        let start = (self.index * self.size).min(items.len());
        let end = (start + self.size).min(items.len());
        &items[start..end]
    }

    /// 是否还有下一页。
    pub fn has_next(self) -> bool {
        self.index + 1 < self.total
    }

    /// 上一页与下一页按钮，没有时为空。
    pub fn navigation(self, prefix: &str) -> Vec<Value> {
        let mut row = Vec::new();
        if self.index > 0 {
            row.push(button("⬅️ 上一页", format!("{prefix}:page-prev")));
        }
        if self.has_next() {
            row.push(button("下一页 ➡️", format!("{prefix}:page-next")));
        }
        if row.is_empty() {
            Vec::new()
        } else {
            vec![Value::Array(row)]
        }
    }
}

/// `format_markdown_table`。
pub(crate) fn markdown_table(headers: &[&str], rows: &[Vec<String>]) -> String {
    let cell = |text: &str| text.replace('\n', "<br>").replace('|', "\\|");
    let line = |cells: Vec<String>| format!("| {} |", cells.join(" | "));
    let mut lines = vec![
        line(headers.iter().map(|text| cell(text)).collect()),
        line(vec!["---".to_owned(); headers.len()]),
    ];
    lines.extend(
        rows.iter()
            .map(|row| line(row.iter().map(|text| cell(text)).collect())),
    );
    lines.join("\n")
}

/// 用户输入里的全部编号；大到无法表示的编号不会存在，取最大值。
pub(crate) fn numbers(text: &str) -> Vec<i64> {
    text.split(|c: char| !is_digit(c))
        .filter(|part| !part.is_empty())
        .map(parse_number)
        .collect()
}

/// 整段文本就是一个编号。
pub(crate) fn number(text: &str) -> Option<i64> {
    (!text.is_empty() && text.chars().all(is_digit)).then(|| parse_number(text))
}

/// 十进制数字，包括全角数字。
fn is_digit(c: char) -> bool {
    c.is_ascii_digit() || ('０'..='９').contains(&c)
}

fn parse_number(text: &str) -> i64 {
    let ascii = |c: char| match u32::from(c).checked_sub(u32::from('０')) {
        Some(digit) if digit < 10 => char::from_digit(digit, 10).unwrap_or(c),
        _ => c,
    };
    let digits: String = text.chars().map(ascii).collect();
    digits.parse().unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_are_clamped() {
        let items: Vec<i32> = (0..13).collect();
        let page = Page::new(items.len(), 9, 6);
        assert_eq!((page.index, page.total), (2, 3));
        assert_eq!(page.slice(&items), [12]);
        assert!(!page.has_next());
        let empty = Page::new(0, 3, 6);
        assert_eq!((empty.index, empty.total), (0, 1));
        assert!(empty.slice(&items[..0]).is_empty());
        assert!(empty.navigation("x").is_empty());
    }

    #[test]
    fn numbers_are_extracted_from_free_text() {
        assert_eq!(numbers("1, 2 和３"), [1, 2, 3]);
        assert_eq!(numbers("99999999999999999999"), [i64::MAX]);
        assert_eq!(number("12"), Some(12));
        for text in ["", "1 2", "-1", "1_2", "一"] {
            assert_eq!(number(text), None, "{text}");
        }
    }
}
