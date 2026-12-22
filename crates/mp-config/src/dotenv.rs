//! 与 python-dotenv 1.2 行为一致的 `.env` 读写。
//!
//! dotenvy 的语法与 python-dotenv 不同（坏行直接报错、`$VAR` 也会展开、单引号不展开），
//! 而 `app.env` 必须和 Python 版互通，所以这里按 python-dotenv 的解析器逐条移植：
//! 坏行跳过并告警，所有值（含单引号）都做 `${VAR}`/`${VAR:-默认}` 展开，
//! 写回时保留其他行原文、目标行统一写成 `KEY='value'`。

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use tracing::warn;

use crate::value::is_py_space;

/// 一条解析结果，对应 python-dotenv 的 `Binding`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Binding {
    /// 键；注释、空白与坏行为 `None`
    pub key: Option<String>,
    /// 值；没有 `=` 时为 `None`
    pub value: Option<String>,
    /// 原文（含前导空行），写回时原样保留
    pub original: String,
    /// 是否为无法解析的坏行
    pub error: bool,
    /// 起始行号（从 1 开始）
    pub line: usize,
}

/// 读取文本文件，严格 UTF-8，并像 Python 文本模式一样把 `\r\n`、`\r` 统一成 `\n`。
///
/// 文件不存在时返回 `None`。
pub fn read_text(path: &Path) -> io::Result<Option<String>> {
    match fs::read(path) {
        Ok(bytes) => {
            let text = String::from_utf8(bytes)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            Ok(Some(normalize_newlines(&text)))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

pub(crate) fn normalize_newlines(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// 解析 `.env` 文本（应已统一换行），文首的 BOM 会被去掉。
#[must_use]
pub fn parse(text: &str) -> Vec<Binding> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut bindings = Vec::new();
    let mut pos = 0;
    let mut line = 1;
    while pos < text.len() {
        let start = pos;
        let binding = parse_binding(text, &mut pos, line);
        line += text[start..pos].matches(['\n', '\r']).count()
            - text[start..pos].matches("\r\n").count();
        bindings.push(binding);
    }
    bindings
}

fn is_inline_space(c: char) -> bool {
    is_py_space(c) && c != '\r' && c != '\n'
}

fn peek(text: &str, pos: usize) -> Option<char> {
    text[pos..].chars().next()
}

fn skip_while(text: &str, pos: usize, pred: impl Fn(char) -> bool) -> usize {
    text[pos..]
        .char_indices()
        .find(|&(_, c)| !pred(c))
        .map_or(text.len(), |(offset, _)| pos + offset)
}

fn parse_binding(text: &str, pos: &mut usize, line: usize) -> Binding {
    let mark = *pos;
    *pos = skip_while(text, *pos, is_py_space);
    if *pos >= text.len() {
        return Binding {
            key: None,
            value: None,
            original: text[mark..*pos].to_owned(),
            error: false,
            line,
        };
    }
    let mut cursor = *pos;
    if let Ok((key, value)) = parse_statement(text, &mut cursor) {
        *pos = cursor;
        Binding {
            key,
            value,
            original: text[mark..*pos].to_owned(),
            error: false,
            line,
        }
    } else {
        // 出错位置之后读到行尾（与 `_rest_of_line` 一致：`\r` 优先于 `\r\n`）。
        let mut end = skip_while(text, cursor, |c| c != '\r' && c != '\n');
        if let Some(c @ ('\r' | '\n')) = peek(text, end) {
            end += c.len_utf8();
        }
        *pos = end;
        Binding {
            key: None,
            value: None,
            original: text[mark..*pos].to_owned(),
            error: true,
            line,
        }
    }
}

type Statement = (Option<String>, Option<String>);

/// 解析一条语句；失败时 `pos` 停在失败的那个子表达式开头。
fn parse_statement(text: &str, pos: &mut usize) -> Result<Statement, ()> {
    // `(?:export[^\S\r\n]+)?`
    if text[*pos..].starts_with("export") {
        let after = *pos + "export".len();
        let end = skip_while(text, after, is_inline_space);
        if end > after {
            *pos = end;
        }
    }
    let key = match peek(text, *pos) {
        Some('#') => None,
        Some('\'') => {
            let body_start = *pos + 1;
            let close = text[body_start..].find('\'').ok_or(())?;
            if close == 0 {
                return Err(());
            }
            *pos = body_start + close + 1;
            Some(text[body_start..body_start + close].to_owned())
        }
        _ => {
            let end = skip_while(text, *pos, |c| c != '=' && c != '#' && !is_py_space(c));
            if end == *pos {
                return Err(());
            }
            let key = text[*pos..end].to_owned();
            *pos = end;
            Some(key)
        }
    };
    *pos = skip_while(text, *pos, is_inline_space);
    let value = if peek(text, *pos) == Some('=') {
        *pos = skip_while(text, *pos + 1, is_inline_space);
        Some(parse_value(text, pos)?)
    } else {
        None
    };
    // `(?:[^\S\r\n]*#[^\r\n]*)?`
    let after_space = skip_while(text, *pos, is_inline_space);
    if peek(text, after_space) == Some('#') {
        *pos = skip_while(text, after_space, |c| c != '\r' && c != '\n');
    }
    // `[^\S\r\n]*(?:\r\n|\n|\r|$)`
    let after_space = skip_while(text, *pos, is_inline_space);
    match peek(text, after_space) {
        None => *pos = after_space,
        Some('\n') => *pos = after_space + 1,
        Some('\r') => {
            *pos = after_space
                + if text[after_space..].starts_with("\r\n") {
                    2
                } else {
                    1
                };
        }
        Some(_) => return Err(()),
    }
    Ok((key, value))
}

fn parse_value(text: &str, pos: &mut usize) -> Result<String, ()> {
    match peek(text, *pos) {
        Some(quote @ ('\'' | '"')) => {
            let body_start = *pos + 1;
            let mut chars = text[body_start..].char_indices();
            let close = loop {
                match chars.next() {
                    None => return Err(()),
                    Some((_, '\\')) => {
                        if chars.next().is_none() {
                            return Err(());
                        }
                    }
                    Some((offset, c)) if c == quote => break offset,
                    Some(_) => {}
                }
            };
            *pos = body_start + close + 1;
            let raw = &text[body_start..body_start + close];
            Ok(if quote == '\'' {
                decode_escapes(raw, |c| matches!(c, '\\' | '\'').then_some(c))
            } else {
                decode_escapes(raw, |c| match c {
                    '\\' | '\'' | '"' => Some(c),
                    'a' => Some('\u{7}'),
                    'b' => Some('\u{8}'),
                    'f' => Some('\u{c}'),
                    'n' => Some('\n'),
                    'r' => Some('\r'),
                    't' => Some('\t'),
                    'v' => Some('\u{b}'),
                    _ => None,
                })
            })
        }
        None | Some('\n' | '\r') => Ok(String::new()),
        Some(_) => {
            let end = skip_while(text, *pos, |c| c != '\r' && c != '\n');
            let part = &text[*pos..end];
            *pos = end;
            Ok(strip_inline_comment(part)
                .trim_end_matches(is_py_space)
                .to_owned())
        }
    }
}

/// `re.sub(r"\s+#.*", "", part)`：从第一个“空白后紧跟 #”的空白段开始截断。
fn strip_inline_comment(part: &str) -> &str {
    let mut run_start: Option<usize> = None;
    for (index, c) in part.char_indices() {
        if is_py_space(c) {
            run_start.get_or_insert(index);
        } else if c == '#' {
            if let Some(start) = run_start {
                return &part[..start];
            }
        } else {
            run_start = None;
        }
    }
    part
}

fn decode_escapes(raw: &str, map: impl Fn(char) -> Option<char>) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\'
            && let Some(mapped) = chars.peek().copied().and_then(&map)
        {
            out.push(mapped);
            chars.next();
            continue;
        }
        out.push(c);
    }
    out
}

/// 解析并展开变量，得到 `dotenv_values` 的结果（重复键保留首次位置、取最后的值）。
///
/// 展开时先查本文件已解析的键，再查 `environ`（python-dotenv 的 `override=True`）。
#[must_use]
pub fn values(text: &str, environ: &BTreeMap<String, String>) -> Vec<(String, Option<String>)> {
    let mut out: Vec<(String, Option<String>)> = Vec::new();
    for binding in parse(text) {
        if binding.error {
            warn!(
                "python-dotenv could not parse statement starting at line {}",
                binding.line
            );
        }
        let Some(key) = binding.key else { continue };
        let resolved = binding
            .value
            .map(|value| interpolate(&value, &out, environ));
        if let Some(slot) = out.iter_mut().find(|(k, _)| *k == key) {
            slot.1 = resolved;
        } else {
            out.push((key, resolved));
        }
    }
    out
}

/// 读取 `.env` 文件并展开变量；文件不存在或不是普通文件时返回空表。
pub fn read_values(
    path: &Path,
    environ: &BTreeMap<String, String>,
) -> io::Result<Vec<(String, Option<String>)>> {
    if !path.is_file() {
        return Ok(Vec::new());
    }
    Ok(read_text(path)?.map_or_else(Vec::new, |text| values(&text, environ)))
}

/// 展开 `${NAME}` 与 `${NAME:-默认}`；`$NAME` 不展开。
fn interpolate(
    value: &str,
    resolved: &[(String, Option<String>)],
    environ: &BTreeMap<String, String>,
) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(start) = rest.find("${") {
        let body = &rest[start + 2..];
        let name_end = body.find(['}', ':']).unwrap_or(body.len());
        let name = &body[..name_end];
        let tail = &body[name_end..];
        let parsed = if tail.starts_with('}') {
            Some((None, name_end + 1))
        } else if let Some(after) = tail.strip_prefix(":-") {
            after
                .find('}')
                .map(|close| (Some(&after[..close]), name_end + 2 + close + 1))
        } else {
            None
        };
        if let Some((default, consumed)) = parsed {
            out.push_str(&rest[..start]);
            let found = resolved
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.as_deref())
                .or_else(|| environ.get(name).map(|v| Some(v.as_str())));
            match found {
                Some(Some(v)) => out.push_str(v),
                Some(None) => {}
                None => out.push_str(default.unwrap_or("")),
            }
            rest = &body[consumed..];
        } else {
            // 这里不是变量，原样保留 `$` 并从下一个字符继续找。
            out.push_str(&rest[..=start]);
            rest = &rest[start + 1..];
        }
    }
    out.push_str(rest);
    out
}

/// python-dotenv `set_key(..., quote_mode="always")`：替换所有同名行，没有则追加。
pub fn set_key(path: &Path, key: &str, value: &str) -> io::Result<()> {
    let escaped = value.replace('\\', "\\\\").replace('\'', "\\'");
    let line_out = format!("{key}='{escaped}'\n");
    rewrite(path, |source| {
        let mut out = String::new();
        let mut replaced = false;
        let mut missing_newline = false;
        for binding in parse_with_warnings(source) {
            if binding.key.as_deref() == Some(key) {
                out.push_str(&line_out);
                replaced = true;
            } else {
                missing_newline = !binding.original.ends_with('\n');
                out.push_str(&binding.original);
            }
        }
        if !replaced {
            if missing_newline {
                out.push('\n');
            }
            out.push_str(&line_out);
        }
        out
    })
}

/// python-dotenv `unset_key`：文件不存在时只告警；删除所有同名行，返回是否删除了。
pub fn unset_key(path: &Path, key: &str) -> io::Result<bool> {
    if !path.exists() {
        warn!("Can't delete from {} - it doesn't exist.", path.display());
        return Ok(false);
    }
    let mut removed = false;
    rewrite(path, |source| {
        let mut out = String::new();
        for binding in parse_with_warnings(source) {
            if binding.key.as_deref() == Some(key) {
                removed = true;
            } else {
                out.push_str(&binding.original);
            }
        }
        out
    })?;
    if !removed {
        warn!(
            "Key {key} not removed from {} - key doesn't exist.",
            path.display()
        );
    }
    Ok(removed)
}

fn parse_with_warnings(text: &str) -> Vec<Binding> {
    let bindings = parse(text);
    for binding in &bindings {
        if binding.error {
            warn!(
                "python-dotenv could not parse statement starting at line {}",
                binding.line
            );
        }
    }
    bindings
}

/// 与 python-dotenv `rewrite` 相同：在同目录写临时文件（0600），保留原普通文件的权限后原子替换；替换前先同步到磁盘
/// （python-dotenv 不同步）。
///
/// 不跟随符号链接：目标是链接时链接本身被替换成普通文件。
fn rewrite(path: &Path, edit: impl FnOnce(&str) -> String) -> io::Result<()> {
    let source = read_text(path)?.unwrap_or_default();
    let original_mode = fs::symlink_metadata(path)
        .ok()
        .filter(fs::Metadata::is_file)
        .map(|meta| meta.permissions());
    let dir = absolute_parent(path)?;
    let (temp_path, mut file) = create_temp(&dir)?;
    let result = (|| {
        file.write_all(edit(&source).as_bytes())?;
        // 先落盘再替换：断电时要么是旧文件，要么是完整的新文件。
        file.sync_all()?;
        drop(file);
        if let Some(permissions) = original_mode {
            fs::set_permissions(&temp_path, permissions)?;
        }
        fs::rename(&temp_path, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    result
}

fn absolute_parent(path: &Path) -> io::Result<PathBuf> {
    let absolute = std::path::absolute(path)?;
    Ok(absolute
        .parent()
        .map_or_else(|| PathBuf::from("/"), Path::to_path_buf))
}

fn create_temp(dir: &Path) -> io::Result<(PathBuf, fs::File)> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    loop {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = dir.join(format!(".tmp_{}_{n}", std::process::id()));
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        match options.open(&candidate) {
            Ok(file) => return Ok((candidate, file)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interpolation_follows_python_dotenv() {
        let env = BTreeMap::from([("HOME".to_owned(), "/h".to_owned())]);
        let got = values("A='${HOME}'\nB=$HOME\nC=${X:-d}\nD=${A}${Y\n", &env);
        assert_eq!(
            got,
            vec![
                ("A".into(), Some("/h".into())),
                ("B".into(), Some("$HOME".into())),
                ("C".into(), Some("d".into())),
                ("D".into(), Some("/h${Y".into())),
            ]
        );
    }

    #[test]
    fn bad_lines_are_skipped() {
        // 单引号值可以跨行：A 的值吞到 `C='` 为止，随后的 `x' y` 让整条语句作废。
        let got = values("A='open\nB=2\nC='x' y\nD\n", &BTreeMap::new());
        assert_eq!(got, vec![("D".into(), None)]);
        let got = values("A='open\nB=2\n", &BTreeMap::new());
        assert_eq!(got, vec![("B".into(), Some("2".into()))]);
    }
}
