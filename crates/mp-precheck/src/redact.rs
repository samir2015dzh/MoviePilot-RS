//! 去掉输出里的密钥。
//!
//! 报告的每一段文字输出前都经过 [`Redactor::clean`]。它在自检用的 [`Secrets`]（部署设置里的密钥值、常见写法）之外
//! 再加三条：整个网址都不显示，`键=值` 形式的参数值不显示，看起来像密钥的长串不显示。宁可多遮：识别词和规则里被误遮的
//! 部分，用户可以按「第几行」去原处看。

use std::sync::LazyLock;

use mp_config::Settings;
use mp_diagnosis::doctor::mask::Secrets;
use regex::{NoExpand, Regex};

const MASK: &str = "<已隐藏>";
/// 片段最多显示的字符数。
const SNIPPET_CHARS: usize = 60;

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("固定正则")
}

/// 文字清理器。
#[derive(Debug, Clone, Default)]
pub struct Redactor {
    secrets: Secrets,
}

/// 像密钥的长串：字母数字混排 16 个以上、纯字母数字 30 个以上，或带 `-_+/=` 且大小写与数字俱全的 28 个以上。
fn looks_secret(token: &str) -> bool {
    let digit = token.contains(|c: char| c.is_ascii_digit());
    let lower = token.contains(|c: char| c.is_ascii_lowercase());
    let upper = token.contains(|c: char| c.is_ascii_uppercase());
    if token.bytes().all(|b| b.is_ascii_alphanumeric()) {
        let mixed = digit && (lower || upper);
        return (mixed && token.len() >= 16) || token.len() >= 30;
    }
    (digit && lower && upper && token.len() >= 28)
        || token
            .split(['-', '_', '+', '/', '='])
            .any(|part| part.len() >= 16 && looks_secret(part))
}

impl Redactor {
    /// 收集部署设置里的密钥值。
    #[must_use]
    pub fn from_settings(settings: &Settings) -> Self {
        Self {
            secrets: Secrets::from_settings(settings),
        }
    }

    /// 清理一段要输出的文字；控制字符与改变显示方向的字符写成转义，避免扰乱终端。
    #[must_use]
    pub fn clean(&self, text: &str) -> String {
        static URL: LazyLock<Regex> =
            LazyLock::new(|| regex(r#"(?i)\b([a-z][a-z0-9+.-]*)(:|\\:)(\\?/){2}[^\s"'<>」]*"#));
        static NAMED: LazyLock<Regex> = LazyLock::new(|| {
            regex(
                r"(?i)([a-z0-9_-]*(?:key|token|secret|passw(?:or)?d|pwd|cookie|credential|signature)[a-z0-9_-]*\s*[:=]\s*)[^\s&,;」]+",
            )
        });
        static PARAM: LazyLock<Regex> =
            LazyLock::new(|| regex(r"([?&][A-Za-z0-9_.-]+=)[^\s&」]{6,}"));
        static TOKEN: LazyLock<Regex> = LazyLock::new(|| regex(r"[A-Za-z0-9_+/=-]{16,}"));
        static UUID: LazyLock<Regex> = LazyLock::new(|| {
            regex(r"(?i)\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b")
        });
        // 先处理原文：转义控制字符会打断配置里的多行密钥值。
        let text = self.secrets.clean(text);
        let text = URL.replace_all(&text, format!("${{1}}://{MASK}"));
        let text = NAMED.replace_all(&text, format!("${{1}}{MASK}"));
        let text = PARAM.replace_all(&text, format!("${{1}}{MASK}"));
        let text = UUID.replace_all(&text, NoExpand(MASK));
        let text = TOKEN.replace_all(&text, |found: &regex::Captures<'_>| {
            if looks_secret(&found[0]) {
                MASK.to_owned()
            } else {
                found[0].to_owned()
            }
        });
        let mut out = String::with_capacity(text.len());
        for c in text.chars() {
            let hidden = matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
            if c.is_control() || hidden {
                out.extend(c.escape_unicode());
            } else {
                out.push(c);
            }
        }
        out
    }

    /// 规则原文的片段：先清理再截断（先截断会把密钥切短，认不出来），加上引号。
    #[must_use]
    pub fn snippet(&self, text: &str) -> String {
        let text = self.clean(text);
        let mut chars = text.chars();
        let mut shown: String = chars.by_ref().take(SNIPPET_CHARS).collect();
        if chars.next().is_some() {
            shown.push('…');
        }
        format!("「{shown}」")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hides_urls_parameters_and_long_tokens() {
        let redactor = Redactor::default();
        for (text, secret) in [
            ("https://site.example/rss?passkey=abc123", "abc123"),
            (r"https:\/\/user:pw@site.example\/x", "pw@"),
            ("postgresql://u:pw@db.example/x", "pw@"),
            ("?uid=1&sign=abcdef12", "abcdef12"),
            ("passkey=ab1", "ab1"),
            ("X-Api-Key: abcd", "abcd"),
            ("a 0123456789abcdef0123456789abcdef b", "0123456789abcdef"),
            ("名称aB3dE5gH7jK9mN1pQ3后", "aB3dE5gH7"),
            ("aB3-dE5_gH7+jK9/mN1=pQ3-rS5tU7", "dE5_gH7"),
            ("00000000-1111-2222-3333-444455556666", "444455556666"),
        ] {
            let cleaned = redactor.clean(text);
            assert!(!cleaned.contains(secret), "{text} -> {cleaned}");
            assert!(cleaned.contains(MASK) || cleaned.contains("REDACTED"));
        }
    }

    #[test]
    fn keeps_ordinary_rules_readable() {
        let redactor = Redactor::default();
        for text in [
            r"(?<=S01)E\d{2,3}|[\[【]片名",
            "Show-Name-S01E02-1080p",
            "subscriptionsearchbatch、transfersettlementreceipt",
            "f3a7c1d9e2b4",
            "第 <> 集 >> EP+1",
            "/config/logs",
        ] {
            assert_eq!(redactor.clean(text), text);
        }
        assert_eq!(redactor.clean("a\u{1b}[31m\nb"), "a\\u{1b}[31m\\u{a}b");
    }

    #[test]
    fn snippets_are_cleaned_before_they_are_cut() {
        let secret = "0123456789abcdef0123456789abcdef";
        let text = format!("{}{secret}", "字 ".repeat(25));
        let shown = Redactor::default().snippet(&text);
        assert!(!shown.contains("01234"), "{shown}");
        let long = Redactor::default().snippet(&"字".repeat(100));
        assert_eq!(long.chars().count(), SNIPPET_CHARS + 3);
    }
}
