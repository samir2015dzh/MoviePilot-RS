//! Python 与 Rust 两边正则写法的差异。
//!
//! 能不能编译由正式代码决定，这里只做两件事：把编译错误翻译成看得懂的原因与改法（[`explain`]）；找出「两边都能编译、
//! 匹配结果却不同」的已知写法（[`notes`]）。已知写法来自与 Python 实际运行结果的逐条对照（`contracts/precheck/rules.json`），
//! 没有对照过的差异不会提示。
//!
//! Python 版识别词用第三方 `regex` 模块，过滤规则用标准库 `re`，两者支持的写法也不同，见 [`Engine`]。

use mp_meta::regex::Regex;

/// Python 版用哪个正则模块。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Engine {
    /// 第三方 `regex` 模块：识别词、制作组、占位符。
    Words,
    /// 标准库 `re`：过滤规则、屏蔽词、内容变体。
    Rules,
}

/// 一处已知差异。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Note {
    /// 差异是什么；接在「某某」后面读得通。
    pub difference: &'static str,
    /// 怎么改能让两边相同。
    pub advice: &'static str,
}

const NESTED: Note = Note {
    difference: "的方括号里又有一个没加反斜杠的 [，Python 版把它当普通文字，Rust 版当成嵌套的一组，结果不同",
    advice: "要匹配 [ 本身时写成 \\[",
};
const SET_OPERATOR: Note = Note {
    difference: "的方括号里有连着的 &&、-- 或 ~~，Rust 版把它们当成集合运算，结果可能不同",
    advice: "重复的符号只写一个；减号放在方括号的最前或最后，或写成 \\-",
};
const FUZZY: Note = Note {
    difference: "用了 {e<=1} 这类允许写错几个字的模糊匹配，Rust 版没有这个功能，会当成普通文字，匹配不到",
    advice: "改成把可能的写法用 | 逐个列出来",
};
const ANGLE: Note = Note {
    difference: "里的 \\< 或 \\>，Python 版表示尖括号本身，Rust 版表示单词的开头或结尾，结果不同",
    advice: "去掉反斜杠，直接写 < 或 >",
};
const NAMED_CHAR: Note = Note {
    difference: "用了 \\N{…} 按名称写字符，Rust 版不认识，匹配不到",
    advice: "直接写出那个字符",
};
const HORIZONTAL: Note = Note {
    difference: "里的 \\h，Python 版识别词里表示空格，Rust 版表示十六进制数字，结果不同",
    advice: "写成 [ \\t] 或 \\s",
};

/// `{…}` 里是否是 `regex` 模块的模糊匹配写法，例如 `{e}`、`{e<=1}`、`{1<=s<=2}`。
fn is_fuzzy(inside: &str) -> bool {
    let limit = |c: char| c.is_ascii_digit() || matches!(c, '<' | '>' | '=' | '+' | ' ');
    inside.split([',', ':']).next().is_some_and(|first| {
        let kinds = first.trim_matches(limit);
        matches!(kinds, "e" | "i" | "s" | "d")
    })
}

/// 找出能用但结果可能不同的写法，每种只报一次。
#[must_use]
pub fn notes(pattern: &str, engine: Engine) -> Vec<Note> {
    let mut found = Vec::new();
    let mut add = |note: Note| {
        if !found.contains(&note) {
            found.push(note);
        }
    };
    let chars: Vec<char> = pattern.chars().collect();
    // 方括号内：记录第一个字符的位置，那里的 `]` 是普通文字。
    let mut class_start: Option<usize> = None;
    let mut index = 0;
    while index < chars.len() {
        let c = chars[index];
        let next = chars.get(index + 1).copied();
        if c == '\\' {
            match next {
                Some('<' | '>') => add(ANGLE),
                Some('N') if chars.get(index + 2) == Some(&'{') => add(NAMED_CHAR),
                Some('h') => add(HORIZONTAL),
                _ => {}
            }
            index += 2;
            continue;
        }
        if let Some(start) = class_start {
            match c {
                ']' if index > start => class_start = None,
                '[' => add(NESTED),
                '&' | '-' | '~' if next == Some(c) => add(SET_OPERATOR),
                _ => {}
            }
        } else if c == '[' {
            class_start = Some(index + if next == Some('^') { 2 } else { 1 });
            index = class_start.unwrap_or(index);
            if chars.get(index) == Some(&'\\') {
                continue;
            }
            if chars.get(index) == Some(&'[') {
                add(NESTED);
            }
        } else if c == '{' && engine == Engine::Words {
            let inside: String = chars[index + 1..]
                .iter()
                .take_while(|c| **c != '}')
                .collect();
            if is_fuzzy(&inside) {
                add(FUZZY);
            }
        }
        index += 1;
    }
    found
}

/// 编译错误的原因与改法；`error` 是正则引擎的英文说明。
#[must_use]
pub fn explain(error: &str, pattern: &str) -> (String, &'static str) {
    // 底层引擎的说明带着多行原文与指示位置的箭头，只取最后的原因。
    let reason = error
        .rsplit("error: ")
        .next()
        .unwrap_or(error)
        .trim()
        .lines()
        .next()
        .unwrap_or_default();
    let has = |text: &str| error.contains(text);
    let tail = || reason.rsplit(": ").next().unwrap_or_default().to_owned();
    if has("Invalid character class") || has("unclosed character class") {
        return (
            "方括号没有配对".into(),
            "检查每个 [ 都有对应的 ]；方括号里面要匹配 [ 本身时写成 \\[，例如 [\\[【]",
        );
    }
    if has("Unknown group flag") {
        return (
            format!("Rust 版不认识 {} 这种括号写法", tail()),
            "去掉它，或换成普通的 ( ) 与 | 写法。识别词里忽略大小写可以用 (?i)",
        );
    }
    if has("Invalid escape") || has("unrecognized escape") {
        return (
            format!("Rust 版不认识反斜杠写法 {}", tail()),
            "要匹配那个字符本身就去掉反斜杠；单词边界写成 \\b",
        );
    }
    if has("Invalid back reference") || has("Invalid group") {
        return (
            "引用了不存在的括号".into(),
            "反斜杠加数字只能引用前面已有的第几对括号，不能用来表示字符编码；要写字符就直接写出来",
        );
    }
    if has("Opening parenthesis") || has("end of string not reached") {
        return (
            "圆括号没有配对".into(),
            "检查每个 ( 都有对应的 )；要匹配括号本身时写成 \\( 和 \\)",
        );
    }
    if has("Target of repeat operator") || has("repetition operator missing") {
        return (
            "*、+、? 或 {} 前面没有可以重复的内容".into(),
            "想表示任意文字时写成 .*；要匹配这个符号本身时在前面加反斜杠",
        );
    }
    if has("size limit") || pattern.len() > 20_000 {
        return (
            "规则太长或重复次数太大，超过了 Rust 版的上限".into(),
            "把规则拆短，或减小 {} 里的次数",
        );
    }
    (
        format!("Rust 版的正则引擎不接受（{reason}）"),
        "按提示改正；拿不准时把这一条拆短，逐段试",
    )
}

/// 替换词里 Python 版会报错、Rust 版却照常替换的写法。
#[must_use]
pub fn replacement_note(pattern: &str, replacement: &str) -> Option<String> {
    let names: Vec<Option<String>> = Regex::new(pattern).ok()?.capture_names();
    let known = |reference: &str| match reference.parse::<usize>() {
        Ok(number) => number < names.len(),
        Err(_) => names.iter().flatten().any(|name| name == reference),
    };
    let mut chars = replacement.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            continue;
        }
        let reference = match chars.next() {
            Some(digit) if digit.is_ascii_digit() => {
                let mut number = digit.to_string();
                while let Some(more) = chars.next_if(char::is_ascii_digit) {
                    number.push(more);
                }
                number
            }
            Some('g') if chars.peek() == Some(&'<') => {
                chars.next();
                chars.by_ref().take_while(|c| *c != '>').collect()
            }
            // Python 不认识的反斜杠字母会报错。
            Some(letter) if letter.is_ascii_alphabetic() && !"abfnrtvxuUN".contains(letter) => {
                return Some(format!(
                    "里有 Python 版不认识的 \\{letter}，这条在 Python 版里一直不起作用，换到 Rust 版后会开始替换"
                ));
            }
            _ => continue,
        };
        if !known(&reference) {
            return Some(format!(
                "引用了不存在的括号 {reference}，这条在 Python 版里一直不起作用，换到 Rust 版后会开始替换，引用的地方变成空的"
            ));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn differences_are_found_once_and_escapes_are_skipped() {
        let words = |pattern| notes(pattern, Engine::Words);
        assert_eq!(words(r"[[ab]c][[]"), [NESTED]);
        assert_eq!(words(r"[\[ab]"), []);
        assert_eq!(words(r"[]&a]"), []);
        assert_eq!(words(r"[^]a&&b]--"), [SET_OPERATOR]);
        assert_eq!(words(r"a--b&&c~~d"), []);
        assert_eq!(words(r"\\<a"), []);
        assert_eq!(words(r"\<a\>"), [ANGLE]);
        assert_eq!(words(r"x{2}y{,3}z{a}\{e\}"), []);
        assert_eq!(words(r"(?:x){1<=e<=3:[a-z]}"), [FUZZY]);
        assert_eq!(notes(r"x{e}", Engine::Rules), []);
    }

    #[test]
    fn multi_line_errors_keep_only_the_reason() {
        let error = "Parsing error at position 0: regex parse error:\n    (?i)[z-a]\n         ^^^\nerror: invalid character class range, the start must be <= the end";
        let (reason, _) = explain(error, "[z-a]");
        assert!(reason.contains("invalid character class range"), "{reason}");
        assert!(
            !reason.contains('^') && !reason.contains("(?i)"),
            "{reason}"
        );
    }
}
