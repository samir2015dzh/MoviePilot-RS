//! 网址里 `@` 前面的用户名与口令（Python `_sanitize_uri_userinfo`）。

use mp_config::is_py_space;

use super::REDACTED;

fn scheme_char(char: char) -> bool {
    char.is_ascii_alphanumeric() || matches!(char, '+' | '-' | '.')
}

/// `:` 后面（允许夹反斜杠转义的）双斜杠之后的位置。
fn authority_start(value: &[char], scheme_end: usize) -> Option<usize> {
    if value.get(scheme_end) != Some(&':') {
        return None;
    }
    let mut cursor = scheme_end + 1;
    for _ in 0..2 {
        while value.get(cursor) == Some(&'\\') {
            cursor += 1;
        }
        if value.get(cursor) != Some(&'/') {
            return None;
        }
        cursor += 1;
    }
    Some(cursor)
}

fn starts_scheme(value: &[char], start: usize) -> bool {
    if !value.get(start).is_some_and(char::is_ascii_alphabetic) {
        return false;
    }
    let mut end = start + 1;
    while value.get(end).copied().is_some_and(scheme_char) {
        end += 1;
    }
    authority_start(value, end).is_some()
}

fn next_authority(value: &[char], mut from: usize) -> Option<usize> {
    loop {
        let scheme_end = from + value.get(from..)?.iter().position(|char| *char == ':')?;
        let mut scheme_start = scheme_end;
        while scheme_start > 0 && scheme_char(value[scheme_start - 1]) {
            scheme_start -= 1;
        }
        if scheme_start < scheme_end
            && value[scheme_start].is_ascii_alphabetic()
            && let Some(start) = authority_start(value, scheme_end)
        {
            return Some(start);
        }
        from = scheme_end + 1;
    }
}

pub(super) fn sanitize(text: &str, truncated: bool) -> String {
    let value: Vec<char> = text.chars().collect();
    let mut out = String::new();
    let mut emitted = 0;
    let mut from = 0;
    while let Some(start) = next_authority(&value, from) {
        let mut end = start;
        let mut seen_userinfo = false;
        while let Some(&char) = value.get(end) {
            if is_py_space(char) || matches!(char, '/' | '?' | '#') {
                break;
            }
            if char == '@' {
                seen_userinfo = true;
            } else if matches!(char, ',' | ';' | '|')
                && (seen_userinfo || starts_scheme(&value, end + 1))
            {
                break;
            }
            end += 1;
        }
        if truncated && end == value.len() {
            // 截断处可能正好切掉 `@`，整段按凭据处理。
            out.extend(&value[emitted..start]);
            out.push_str(REDACTED);
            emitted = end;
            from = end;
            continue;
        }
        let Some(at) = value[start..end].iter().rposition(|char| *char == '@') else {
            from = end;
            continue;
        };
        out.extend(&value[emitted..start]);
        out.push_str(REDACTED);
        out.push('@');
        emitted = start + at + 1;
        from = end.max(emitted);
    }
    out.extend(&value[emitted..]);
    out
}
